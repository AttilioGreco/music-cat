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
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufStream},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

fn write_wav(path: &Path, data_len: u32) -> io::Result<()> {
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
    file.write_all(&vec![0; data_len as usize])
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

    async fn wait_for_scan(&mut self) -> Result<()> {
        while self.command("status\n").await?.contains("updating_db: ") {
            assert_eq!(
                self.command("idle update\n").await?,
                "changed: update\nOK\n"
            );
        }
        Ok(())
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
            write_wav(&root.join(path), 80_000)?;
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
            mcatd::OutputConfig::Null,
            None,
        ));
        let mut first = Client::connect(addr).await?;

        assert_eq!(
            first.command("lsinfo\n").await?,
            "directory: a\ndirectory: b\nOK\n"
        );
        let listing = first.command("lsinfo a\n").await?;
        assert!(listing.contains("file: a/one.wav\nLast-Modified: 2026-01-02T03:04:05Z\n"));
        assert!(listing.contains("\nTime: 5\nduration: 5.000\n"));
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
        assert!(status.contains("\nstate: play\nsong: 1\nsongid: 2\nelapsed: "));
        assert!(status.contains("nextsong: 2\nnextsongid: 3\n"));
        assert_eq!(first.command("next\n").await?, "OK\n");
        let current = first.command("currentsong\n").await?;
        assert!(current.starts_with("file: b/three.wav\n"));
        assert!(current.contains("Pos: 2\nId: 3\n"));

        assert_eq!(
            first
                .command("command_list_ok_begin\nping\ngetvol\ncommand_list_end\n")
                .await?,
            "list_OK\nlist_OK\nOK\n"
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
        first.wait_for_scan().await?;
        assert_eq!(first.command("idle database\nnoidle\n").await?, "OK\n");
        assert!(first.command("stats\n").await?.contains("songs: 3\n"));

        server.abort();
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn duplicate_search_lists_nested_copies_and_notifies_only_explicit_idle() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        for dir in ["album/disc", "album/backup/album/disc"] {
            fs::create_dir_all(root.join(dir))?;
            write_wav(&root.join(dir).join("one.wav"), 16_000)?;
            write_wav(&root.join(dir).join("two.wav"), 32_000)?;
        }
        let db_path = temp.path().join("library.db");
        let mut library = Library::open(&db_path, &root)?;
        assert_eq!(library.update()?.added, 4);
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
            mcatd::OutputConfig::Null,
            None,
        ));
        let mut client = Client::connect(addr).await?;
        let mut observer = Client::connect(addr).await?;
        let commands = client.command("commands\n").await?;
        for command in [
            "mcat_dupes",
            "mcat_dupes_cancel",
            "mcat_dupes_scan",
            "mcat_dupes_songs",
            "mcat_dupes_trash",
            "mcat_dupes_trash_all",
        ] {
            assert!(commands.contains(&format!("command: {command}\n")));
        }
        assert_eq!(client.command("mcat_dupes_cancel\n").await?, "OK\n");
        assert_eq!(client.command("mcat_dupes\n").await?, "state: idle\nOK\n");

        let mut previous = 0;
        for _ in 0..2 {
            assert_eq!(client.command("mcat_dupes_scan\n").await?, "OK\n");
            let listing = loop {
                assert_eq!(client.command("idle mcat_dupes\n").await?, "changed: mcat_dupes\nOK\n");
                let listing = client.command("mcat_dupes\n").await?;
                if !listing.contains("state: scanning\n") {
                    break listing;
                }
            };
            let (id, _) = listing.split_once('\n').context("missing scan line")?;
            let id: u64 = id.strip_prefix("scan: ").context("missing scan ID")?.parse()?;
            assert!(id > previous);
            assert_eq!(listing, format!("scan: {id}\nstate: done\ngroup: 0\nsongs: 2\nbytes: 48088\nroot: album\nroot: album/backup/album\nOK\n"));
            assert_eq!(client.command(&format!("mcat_dupes_songs {id} 0\n")).await?,
                "size: 16044\ncopy: album/disc/one.wav\ncopy: album/backup/album/disc/one.wav\nsize: 32044\ncopy: album/disc/two.wav\ncopy: album/backup/album/disc/two.wav\nOK\n");
            assert_eq!(client.command(&format!("mcat_dupes_songs {previous} 0\n")).await?,
                "ACK [50@0] {mcat_dupes_songs} no such finished duplicate search\n");
            assert_eq!(client.command(&format!("mcat_dupes_songs {id} 1\n")).await?,
                "ACK [50@0] {mcat_dupes_songs} no such duplicate group\n");
            previous = id;
        }

        loop {
            let response = observer.command("idle\nnoidle\n").await?;
            assert!(!response.contains("mcat_dupes"));
            if response == "OK\n" {
                break;
            }
            assert!(response.starts_with("changed: "));
        }
        assert_eq!(observer.command("idle mcat_dupes\n").await?, "changed: mcat_dupes\nOK\n");
        server.abort();
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn scan_requests_during_an_update_preserve_the_pending_rescan() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        fs::create_dir(&root)?;
        let track = root.join("track.wav");
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_323_045);
        write_wav(&track, 16_000)?;
        File::options()
            .write(true)
            .open(&track)?
            .set_modified(modified)?;
        let db_path = temp.path().join("library.db");
        let mut library = Library::open(&db_path, &root)?;
        assert_eq!(library.update()?.added, 1);
        write_wav(&track, 32_000)?;
        File::options()
            .write(true)
            .open(&track)?
            .set_modified(modified)?;

        // Hold the first scan open until all the commands have reached the server.
        let writer = rusqlite::Connection::open(&db_path)?;
        writer.execute_batch("BEGIN IMMEDIATE")?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(mcatd::serve(
            listener,
            library,
            db_path,
            root,
            Some(SystemTime::now()),
            mcatd::OutputConfig::Null,
            None,
        ));
        let mut client = Client::connect(addr).await?;
        for command in ["update\n", "rescan\n", "update\n"] {
            assert_eq!(client.command(command).await?, "updating_db: 1\nOK\n");
        }
        assert!(
            client
                .command("status\n")
                .await?
                .contains("updating_db: 1\n")
        );
        writer.execute_batch("COMMIT")?;

        client.wait_for_scan().await?;
        assert!(
            client
                .command("lsinfo\n")
                .await?
                .contains("duration: 2.000\n")
        );
        assert_eq!(
            client.command("idle database\nnoidle\n").await?,
            "changed: database\nOK\n"
        );

        server.abort();
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn null_output_advances_then_stops_and_consumes() -> Result<()> {
    timeout(Duration::from_secs(3), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        write_wav(&root.join("first.wav"), 3_200)?;
        write_wav(&root.join("second.wav"), 3_200)?;
        let db_path = root.join("library.db");
        let mut library = Library::open(&db_path, root)?;
        assert_eq!(library.update()?.added, 2);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(mcatd::serve(
            listener,
            library,
            db_path,
            root.to_owned(),
            Some(SystemTime::now()),
            mcatd::OutputConfig::Null,
            None,
        ));
        let mut client = Client::connect(addr).await?;

        assert_eq!(client.command("add first.wav\n").await?, "OK\n");
        assert_eq!(client.command("add second.wav\n").await?, "OK\n");
        assert_eq!(client.command("consume 1\n").await?, "OK\n");
        assert_eq!(client.command("play\n").await?, "OK\n");
        sleep(Duration::from_millis(500)).await;
        let status = client.command("status\n").await?;
        assert!(
            status.contains("\nsongid: 2\n") || status.contains("\nstate: stop\n"),
            "{status}"
        );
        loop {
            let status = client.command("status\n").await?;
            if status.contains("\nstate: stop\n") {
                assert!(status.contains("\nplaylistlength: 0\n"), "{status}");
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        server.abort();
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn null_output_seeks_with_fractional_and_relative_seconds() -> Result<()> {
    timeout(Duration::from_secs(3), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        write_wav(&root.join("track.wav"), 80_000)?;
        let db_path = root.join("library.db");
        let mut library = Library::open(&db_path, root)?;
        assert_eq!(library.update()?.added, 1);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(mcatd::serve(
            listener,
            library,
            db_path,
            root.to_owned(),
            Some(SystemTime::now()),
            mcatd::OutputConfig::Null,
            None,
        ));
        let mut client = Client::connect(addr).await?;

        assert_eq!(client.command("add track.wav\n").await?, "OK\n");
        assert_eq!(client.command("seekid 1 1.25\n").await?, "OK\n");
        assert_eq!(client.command("pause 1\n").await?, "OK\n");
        assert_eq!(client.command("seekcur 1.25\n").await?, "OK\n");
        let status = client.command("status\n").await?;
        assert!(status.contains("\nelapsed: 1.250\ntime: 1:5\n"), "{status}");
        assert_eq!(client.command("seekcur +0.5\n").await?, "OK\n");
        let status = client.command("status\n").await?;
        assert!(status.contains("\nelapsed: 1.750\n"), "{status}");
        assert_eq!(client.command("seekcur -2\n").await?, "OK\n");
        let status = client.command("status\n").await?;
        assert!(status.contains("\nelapsed: 0.000\n"), "{status}");
        server.abort();
        Ok(())
    })
    .await?
}

async fn start_mpd_with_playlists(
    temp: &Path,
    root: &Path,
    playlist_dir: &Path,
) -> Result<(SocketAddr, tokio::task::JoinHandle<io::Result<()>>)> {
    let db_path = temp.join("library.db");
    let mut library = Library::open(&db_path, root)?;
    library.update()?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("binding the MPD test listener")?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(mcatd::serve_with_paths(
        listener,
        library,
        mcatd::ServerPaths {
            db_path,
            music_dir: root.to_owned(),
            playlist_dir: playlist_dir.to_owned(),
            config_path: None,
            metadata: Box::new(mcatd::musicbrainz::Client::new(&Default::default())?),
        },
        Some(SystemTime::now()),
        mcatd::OutputConfig::Null,
        None,
    ));
    Ok((addr, server))
}

#[tokio::test]
async fn mpd_clients_add_filter_matches_to_the_queue() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        fs::create_dir(&root)?;
        for path in ["A-one.wav", "A-two.wav", "B-three.wav"] {
            write_wav(&root.join(path), 80_000)?;
        }
        let (addr, server) =
            start_mpd_with_playlists(temp.path(), &root, &temp.path().join("playlists")).await?;
        let mut client = Client::connect(addr).await?;

        let commands = client.command("commands\n").await?;
        for command in ["findadd", "searchadd"] {
            assert!(
                commands
                    .lines()
                    .any(|line| line == format!("command: {command}"))
            );
            for args in ["", " position 0"] {
                let response = client.command(&format!("{command}{args}\n")).await?;
                assert!(response.starts_with(&format!("ACK [2@0] {{{command}}} ")));
            }
        }

        assert_eq!(client.command("findadd file B-three.wav\n").await?, "OK\n");
        // The startup scan can begin or end between the two snapshots.
        let without_scan = |status: String| status.replace("updating_db: 1\n", "");
        let status = without_scan(client.command("status\n").await?);
        let queue = client.command("playlistinfo\n").await?;
        for command in [
            "findadd file A-\n",
            "findadd file b-three.wav\n",
            "searchadd file missing position 99\n",
        ] {
            assert_eq!(client.command(command).await?, "OK\n");
        }
        assert_eq!(without_scan(client.command("status\n").await?), status);
        assert_eq!(client.command("playlistinfo\n").await?, queue);
        assert_eq!(
            client
                .command("command_list_ok_begin\nsearchadd file a- position 0\ncommand_list_end\n")
                .await?,
            "list_OK\nOK\n"
        );
        let queue = client.command("playlistinfo\n").await?;
        assert_eq!(
            queue
                .lines()
                .filter_map(|line| line.strip_prefix("file: "))
                .collect::<Vec<_>>(),
            ["A-one.wav", "A-two.wav", "B-three.wav"]
        );

        server.abort();
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn mpd_stored_playlists_round_trip() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        let playlist_dir = temp.path().join("playlists");
        fs::create_dir_all(root.join("album/subdir"))?;
        write_wav(&root.join("first.wav"), 16_000)?;
        write_wav(&root.join("album/second.wav"), 16_000)?;
        write_wav(&root.join("album/subdir/third.wav"), 16_000)?;
        let (addr, server) = start_mpd_with_playlists(temp.path(), &root, &playlist_dir).await?;
        let mut client = Client::connect(addr).await?;
        let mut observer = Client::connect(addr).await?;

        assert_eq!(
            client.command("add first.wav\nsave \"Dani J\"\n").await?,
            "OK\n"
        );
        assert_eq!(client.response().await?, "OK\n");
        assert!(
            client
                .command("save \"Dani J\"\n")
                .await?
                .starts_with("ACK [56@0] {save}")
        );
        assert_eq!(
            observer.command("idle stored_playlist\n").await?,
            "changed: stored_playlist\nOK\n"
        );
        assert_eq!(
            client.command("idle playlist\n").await?,
            "changed: playlist\nOK\n"
        );
        let listing = client.command("listplaylists\n").await?;
        assert!(listing.starts_with("playlist: Dani J\nLast-Modified: "));
        assert!(listing.ends_with("Z\nOK\n"));

        assert_eq!(
            client.command("playlistadd \"Dani J\" album 0\n").await?,
            "OK\n"
        );
        let info = client.command("listplaylistinfo \"Dani J\"\n").await?;
        assert_eq!(
            info.lines()
                .filter(|line| line.starts_with("file: "))
                .collect::<Vec<_>>(),
            [
                "file: album/second.wav",
                "file: album/subdir/third.wav",
                "file: first.wav"
            ],
        );
        assert_eq!(
            info.lines()
                .filter(|line| *line == "duration: 1.000")
                .count(),
            3
        );
        assert_eq!(
            client.command("playlistmove \"Dani J\" 2 0\n").await?,
            "OK\n"
        );
        assert_eq!(
            client.command("playlistdelete \"Dani J\" 2:\n").await?,
            "OK\n"
        );
        assert_eq!(client.command("rename \"Dani J\" renamed\n").await?, "OK\n");
        fs::write(
            playlist_dir.join("handmade.m3u"),
            format!(
                "#EXTM3U\n\nmissing.wav\n{}/album/subdir/third.wav\n",
                root.display()
            ),
        )?;
        assert!(
            client
                .command("rename renamed handmade\n")
                .await?
                .starts_with("ACK [56@0] {rename}")
        );
        assert!(
            client
                .command("listplaylist \"Dani J\"\n")
                .await?
                .starts_with("ACK [50@0] {listplaylist}")
        );
        assert_eq!(
            client.command("listplaylist renamed\n").await?,
            "file: first.wav\nfile: album/second.wav\nOK\n"
        );
        assert_eq!(
            client.command("listplaylist handmade\n").await?,
            "file: missing.wav\nfile: album/subdir/third.wav\nOK\n"
        );
        let info = client.command("listplaylistinfo handmade\n").await?;
        assert!(info.starts_with("file: album/subdir/third.wav\n"));
        assert_eq!(
            info.lines()
                .filter(|line| line.starts_with("file: "))
                .count(),
            1
        );

        assert_eq!(client.command("load renamed 1:2 0\n").await?, "OK\n");
        assert_eq!(client.command("load handmade\n").await?, "OK\n");
        assert_eq!(
            fs::read_to_string(playlist_dir.join("handmade.m3u"))?
                .lines()
                .nth(2),
            Some("missing.wav")
        );
        let queue = client.command("playlistinfo\n").await?;
        assert_eq!(
            queue
                .lines()
                .filter(|line| line.starts_with("file: "))
                .collect::<Vec<_>>(),
            [
                "file: album/second.wav",
                "file: first.wav",
                "file: album/subdir/third.wav"
            ],
        );
        assert_eq!(
            client.command("idle playlist\n").await?,
            "changed: playlist\nOK\n"
        );
        assert_eq!(client.command("save renamed append\n").await?, "OK\n");
        assert_eq!(
            fs::read_to_string(playlist_dir.join("renamed.m3u"))?
                .lines()
                .count(),
            5
        );
        assert_eq!(client.command("save renamed replace\n").await?, "OK\n");
        assert_eq!(
            fs::read_to_string(playlist_dir.join("renamed.m3u"))?
                .lines()
                .count(),
            3
        );
        assert_eq!(client.command("playlistclear handmade\n").await?, "OK\n");
        assert_eq!(client.command("listplaylist handmade\n").await?, "OK\n");
        assert_eq!(client.command("rm renamed\n").await?, "OK\n");
        assert!(
            client
                .command("rm renamed\n")
                .await?
                .starts_with("ACK [50@0] {rm}")
        );

        server.abort();
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn mpd_cover_art_uses_binary_chunks() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        fs::create_dir_all(root.join("album"))?;
        write_wav(&root.join("album/song.wav"), 16_000)?;
        write_wav(&root.join("no-cover.wav"), 16_000)?;
        let cover: Vec<_> = (0..20_000).map(|pos| (pos % 256) as u8).collect();
        fs::write(root.join("album/COVER.JPG"), &cover)?;
        fs::write(root.join("album/cover.png"), b"lower priority")?;
        let (addr, server) = start_mpd_with_playlists(temp.path(), &root, &temp.path().join("playlists")).await?;
        let mut client = Client::connect(addr).await?;

        assert!(client.command("binarylimit 63\n").await?.starts_with("ACK [2@0] {binarylimit}"));
        assert_eq!(client.command("binarylimit 8192\n").await?, "OK\n");
        let mut received = Vec::new();
        for len in [8192, 8192, 3616] {
            client.send(&format!("albumart album/song.wav {}\n", received.len())).await?;
            assert_eq!(client.line().await?, "size: 20000\n");
            assert_eq!(client.line().await?, format!("binary: {len}\n"));
            let start = received.len();
            received.resize(start + len, 0);
            client.0.read_exact(&mut received[start..]).await?;
            assert_eq!(client.line().await?, "\n");
            assert_eq!(client.line().await?, "OK\n");
        }
        assert_eq!(received, cover);
        assert!(client.command("albumart no-cover.wav 0\n").await?.starts_with("ACK [50@0] {albumart}"));
        assert_eq!(client.command("ping\n").await?, "OK\n");
        assert_eq!(client.command("readpicture album/song.wav 0\n").await?, "OK\n");
        assert_eq!(client.command("ping\n").await?, "OK\n");

        client.send("command_list_ok_begin\nbinarylimit 64\nalbumart album/song.wav 0\nping\ncommand_list_end\n").await?;
        assert_eq!(client.line().await?, "list_OK\n");
        assert_eq!(client.line().await?, "size: 20000\n");
        assert_eq!(client.line().await?, "binary: 64\n");
        let mut bytes = [0; 64];
        client.0.read_exact(&mut bytes).await?;
        assert_eq!(bytes, cover[..64]);
        assert_eq!(client.response().await?, "\nlist_OK\nlist_OK\nOK\n");

        server.abort();
        Ok(())
    }).await?
}
