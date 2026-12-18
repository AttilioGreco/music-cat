use std::{
    fs::{self, File},
    io::Write,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use mcat_core::Library;
use mcatd::{Media, OutputConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const DATA_LEN: u32 = 4_000;

fn write_wav(path: &Path) -> Result<()> {
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + DATA_LEN).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(8_000_u32.to_le_bytes());
    wav.extend(16_000_u32.to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(DATA_LEN.to_le_bytes());
    wav.extend((0..DATA_LEN).map(|i| (i % 251) as u8));
    File::create(path)?.write_all(&wav)?;
    Ok(())
}

struct Reply {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

async fn request(addr: SocketAddr, method: &str, target: &str, headers: &str) -> Result<Reply> {
    let mut stream = TcpStream::connect(addr).await?;
    let request =
        format!("{method} {target} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("no header terminator")?;
    let head = String::from_utf8(raw[..split].to_vec())?;
    let status = head.split(' ').nth(1).context("no status")?.parse()?;
    Ok(Reply {
        status,
        headers: head.to_ascii_lowercase(),
        body: raw[split + 4..].to_vec(),
    })
}

#[tokio::test]
async fn serves_tracks_only_with_the_token() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        fs::create_dir_all(root.join("a"))?;
        write_wav(&root.join("a/one.wav"))?;
        write_wav(&temp.path().join("outside.wav"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(temp.path().join("outside.wav"), root.join("escape.wav"))?;
        let db_path = temp.path().join("library.db");
        let mut library = Library::open(&db_path, &root)?;
        library.update()?;
        let one = library.track_by_path("a/one.wav")?.context("one.wav")?;
        #[cfg(unix)]
        let escape = library.track_by_path("escape.wav")?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let http = TcpListener::bind("127.0.0.1:0").await?;
        let addr = http.local_addr()?;
        let media = Arc::new(Media::new(addr.port())?);
        let server = tokio::spawn(mcatd::serve(
            listener,
            library,
            db_path,
            root.clone(),
            Some(SystemTime::now()),
            OutputConfig::Null,
            Some((http, Arc::clone(&media))),
        ));

        let url = media.track_url(IpAddr::V4(Ipv4Addr::LOCALHOST), &one);
        let target = url
            .strip_prefix(&format!("http://{addr}"))
            .context("unexpected URL")?;
        let [token, kind, name] = target[1..].split('/').collect::<Vec<_>>()[..] else {
            anyhow::bail!("unexpected target {target}");
        };
        assert_eq!((kind, name), ("track", format!("{}.wav", one.id).as_str()));
        assert_eq!(token.len(), 32);
        let content = fs::read(root.join("a/one.wav"))?;

        let full = request(addr, "GET", target, "").await?;
        assert_eq!(full.status, 200);
        assert_eq!(full.body, content);

        let head = request(addr, "HEAD", target, "").await?;
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());
        assert!(
            head.headers
                .contains(&format!("content-length: {}", content.len()))
        );

        let ranged = request(addr, "GET", target, "Range: bytes=100-199\r\n").await?;
        assert_eq!(ranged.status, 206);
        assert_eq!(ranged.body, content[100..200]);
        assert!(
            ranged
                .headers
                .contains(&format!("content-range: bytes 100-199/{}", content.len()))
        );

        let id = one.id;
        let bad_targets = [
            format!("/{}/track/{id}.wav", "0".repeat(32)),
            format!("/track/{id}.wav"),
            format!("/{token}/track/{id}.flac"),
            format!("/{token}/track/{id}"),
            format!("/{token}/track/+{id}.wav"),
            format!("/{token}/track/999.wav"),
            format!("/{token}/track/abc.wav"),
            format!("/{token}/track/..%2F{id}.wav"),
            format!("/{token}/track/..%2Fa%2Fone.wav"),
            format!("/{token}/track/%2e%2e%2fa%2fone.wav"),
            format!("/{token}/track/%ff.wav"),
            format!("/{token}/track/../a/one.wav"),
            format!("/{token}/track/a/one.wav"),
            format!("/{token}/"),
            "/".to_owned(),
        ];
        for bad in &bad_targets {
            assert_eq!(request(addr, "GET", bad, "").await?.status, 404, "{bad}");
        }
        assert_eq!(
            request(addr, "POST", target, "Content-Length: 0\r\n")
                .await?
                .status,
            404
        );

        #[cfg(unix)]
        {
            let escape = escape.context("the scan follows symlinks")?;
            let target = format!("/{token}/track/{}.wav", escape.id);
            assert_eq!(request(addr, "GET", &target, "").await?.status, 404);
        }

        server.abort();
        Ok(())
    })
    .await?
}
