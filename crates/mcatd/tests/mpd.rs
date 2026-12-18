use std::{
    fs::{self, File},
    io::{self, Write},
    net::SocketAddr,
    path::Path,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use mcat_core::Library;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufStream},
    net::{TcpListener, TcpStream},
    time::timeout,
};

fn write_wav(path: &Path) -> io::Result<()> {
    let data_len = 4_000_u32;
    let mut file = File::create(path)?;
    file.write_all(b"RIFF")?;
    file.write_all(&(36 + data_len).to_le_bytes())?;
    file.write_all(b"WAVEfmt ")?;
    file.write_all(&16_u32.to_le_bytes())?;
    file.write_all(&1_u16.to_le_bytes())?;
    file.write_all(&1_u16.to_le_bytes())?;
    file.write_all(&8_000_u32.to_le_bytes())?;
    file.write_all(&16_000_u32.to_le_bytes())?;
    file.write_all(&2_u16.to_le_bytes())?;
    file.write_all(&16_u16.to_le_bytes())?;
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;
    file.write_all(&[0; 4_000])
}

struct Client(BufStream<TcpStream>);

impl Client {
    async fn connect(addr: SocketAddr) -> Result<Self> {
        let mut client = Self(BufStream::new(TcpStream::connect(addr).await?));
        assert_eq!(client.line().await?, "OK MPD 0.24.0\n");
        Ok(client)
    }

    async fn line(&mut self) -> Result<String> {
        let mut line = String::new();
        anyhow::ensure!(
            self.0.read_line(&mut line).await? != 0,
            "MPD closed the connection"
        );
        Ok(line)
    }

    async fn send(&mut self, commands: &str) -> Result<()> {
        self.0.write_all(commands.as_bytes()).await?;
        self.0.flush().await?;
        Ok(())
    }

    async fn response(&mut self) -> Result<String> {
        let mut out = String::new();
        loop {
            let line = self.line().await?;
            out.push_str(&line);
            if line == "OK\n" || line.starts_with("ACK ") {
                return Ok(out);
            }
        }
    }

    async fn command(&mut self, commands: &str) -> Result<String> {
        self.send(commands).await?;
        self.response().await
    }
}

#[tokio::test]
async fn mpd_clients_browse_and_control_the_queue() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        fs::create_dir_all(root.join("a"))?;
        fs::create_dir_all(root.join("b"))?;
        for path in ["a/one.wav", "a/two.wav", "b/three.wav"] {
            write_wav(&root.join(path))?;
        }
        File::options()
            .write(true)
            .open(root.join("a/one.wav"))?
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_323_045))?;
        let db_path = temp.path().join("library.db");
        let mut library = Library::open(&db_path, &root)?;
        assert_eq!(library.update()?.added, 3);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("binding the MPD test listener")?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(mcatd::serve(
            listener,
            library,
            db_path,
            root,
            Some(SystemTime::now()),
        ));
        let mut first = Client::connect(addr).await?;

        assert_eq!(
            first.command("lsinfo\n").await?,
            "directory: a\ndirectory: b\nOK\n"
        );
        let listing = first.command("lsinfo a\n").await?;
        assert!(listing.contains("file: a/one.wav\nLast-Modified: 2026-01-02T03:04:05Z\n"));
        assert!(listing.contains("\nTime: 0\nduration: 0.250\n"));
        assert!(listing.contains("file: a/two.wav\n"));

        assert_eq!(first.command("add \"\"\n").await?, "OK\n");
        let songs = first.command("playlistinfo\n").await?;
        assert_eq!(
            songs
                .lines()
                .filter(|line| line.starts_with("file: "))
                .count(),
            3
        );
        for pos in 0..3 {
            assert!(songs.contains(&format!("Pos: {pos}\nId: {}\n", pos + 1)));
        }
        assert_eq!(first.command("play 1\n").await?, "OK\n");
        let status = first.command("status\n").await?;
        assert!(status.contains("\nstate: play\nsong: 1\nsongid: 2\nelapsed: 0.000\n"));
        assert!(status.contains("nextsong: 2\nnextsongid: 3\n"));
        assert_eq!(first.command("next\n").await?, "OK\n");
        let current = first.command("currentsong\n").await?;
        assert!(current.starts_with("file: b/three.wav\n"));
        assert!(current.contains("Pos: 2\nId: 3\n"));

        assert_eq!(
            first
                .command("command_list_ok_begin\nping\ngetvol\ncommand_list_end\n")
                .await?,
            "list_OK\nvolume: 100\nlist_OK\nOK\n"
        );
        assert_eq!(
            first
                .command("command_list_ok_begin\nping\nunknown\nclear\ncommand_list_end\n")
                .await?,
            "list_OK\nACK [5@1] {unknown} unknown command\n"
        );
        assert_eq!(first.command("moveid 3 0\n").await?, "OK\n");
        assert!(
            first
                .command("status\n")
                .await?
                .contains("\nstate: play\nsong: 0\nsongid: 3\n")
        );

        let mut second = Client::connect(addr).await?;
        first.send("idle player\n").await?;
        assert_eq!(first.response().await?, "changed: player\nOK\n");
        first.send("idle player\n").await?;
        assert_eq!(second.command("pause\n").await?, "OK\n");
        assert_eq!(first.response().await?, "changed: player\nOK\n");
        assert!(
            first
                .command("status\n")
                .await?
                .contains("\nstate: pause\n")
        );
        first.send("idle player\nnoidle\n").await?;
        assert_eq!(first.response().await?, "OK\n");

        assert_eq!(second.command("update a\n").await?, "updating_db: 1\nOK\n");
        assert_eq!(
            first.command("idle database\n").await?,
            "changed: database\nOK\n"
        );
        assert!(first.command("stats\n").await?.contains("songs: 3\n"));

        server.abort();
        Ok(())
    })
    .await?
}
