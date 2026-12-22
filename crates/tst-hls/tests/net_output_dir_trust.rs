//! Output-directory trust and symlink-free file I/O (Unix enforcement).

#![cfg(unix)]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use tst_core::publisher::Publisher;
use tst_hls::{HlsConfig, HlsError, HlsPublisher};

fn scratch(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "hls-trust-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn private_dir(parent: &Path, name: &str) -> PathBuf {
    let d = parent.join(name);
    std::fs::create_dir(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn config(dir: &Path) -> HlsConfig {
    let mut c = HlsConfig::default();
    c.bind = "127.0.0.1:0".parse().unwrap();
    c.output_dir = dir.to_path_buf();
    c
}

fn ts_packets(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; 188 * n];
    for p in v.chunks_mut(188) {
        p[0] = 0x47;
    }
    v
}

#[test]
fn world_writable_output_dir_is_refused() {
    let root = scratch("mode");
    let d = root.join("out");
    std::fs::create_dir(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
    let err = HlsPublisher::with_config(config(&d))
        .err()
        .expect("refused");
    assert!(matches!(err, HlsError::UntrustedOutputDir { .. }), "{err}");
}

#[test]
fn symlinked_output_dir_is_refused() {
    let root = scratch("link");
    let real = private_dir(&root, "real");
    let link = root.join("link");
    symlink(&real, &link).unwrap();
    let err = HlsPublisher::with_config(config(&link))
        .err()
        .expect("refused");
    assert!(matches!(err, HlsError::UntrustedOutputDir { .. }), "{err}");
}

#[test]
fn planted_symlinks_are_not_followed() {
    let root = scratch("plant");
    let d = private_dir(&root, "out");
    let victim = root.join("victim");
    std::fs::write(&victim, b"untouched").unwrap();
    // Planted before construction: the stale-file cleanup removes the link
    // itself and the segment is a fresh regular file.
    symlink(&victim, d.join("segment_00000.ts")).unwrap();
    let mut p = HlsPublisher::with_config(config(&d)).unwrap();
    p.push_ts(&ts_packets(1)).unwrap();
    let meta = std::fs::symlink_metadata(d.join("segment_00000.ts")).unwrap();
    assert!(meta.file_type().is_file());
    // Planted after construction: the playlist write must fail, not follow.
    symlink(&victim, d.join("playlist.m3u8.tmp")).unwrap();
    assert!(p.cut_segment().is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
}

#[test]
fn private_output_dir_works_end_to_end() {
    let root = scratch("ok");
    let d = root.join("fresh"); // created by the segmenter
    let mut p = HlsPublisher::with_config(config(&d)).unwrap();
    p.push_ts(&ts_packets(2)).unwrap();
    p.cut_segment().unwrap();
    assert!(d.join("playlist.m3u8").is_file());
    assert_eq!(
        std::fs::metadata(&d).unwrap().permissions().mode() & 0o077,
        0
    );
}

const UMASK_CHILD_ENV: &str = "HLS_TRUST_UMASK_CHILD_DIR";

/// Child half of `segments_and_playlist_are_never_group_or_other_writable`:
/// the umask is process-wide, so it runs in a re-executed test binary.
#[test]
#[ignore = "run by segments_and_playlist_are_never_group_or_other_writable"]
fn umask_child_writes_hls_files() {
    let Some(dir) = std::env::var_os(UMASK_CHILD_ENV) else {
        return;
    };
    let d = PathBuf::from(dir);
    // SAFETY: umask has no preconditions; this process is the throwaway child.
    unsafe { libc::umask(0o002) };
    std::fs::create_dir(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o750)).unwrap();
    let mut p = HlsPublisher::with_config(config(&d)).unwrap();
    p.push_ts(&ts_packets(2)).unwrap();
    p.cut_segment().unwrap();
    p.push_ts(&ts_packets(2)).unwrap();
    p.cut_segment().unwrap();
}

#[test]
fn segments_and_playlist_are_never_group_or_other_writable() {
    let root = scratch("umask");
    let d = root.join("out");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "umask_child_writes_hls_files",
            "--ignored",
            "--nocapture",
        ])
        .env(UMASK_CHILD_ENV, &d)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // A wedged child must fail this test, not hang it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!(
                "child still running after 30 s; stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    if !status.success() {
        let out = child.wait_with_output().unwrap();
        panic!(
            "child failed: {status}; stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let mut seen = Vec::new();
    for entry in std::fs::read_dir(&d).unwrap() {
        let entry = entry.unwrap();
        let mode = entry.metadata().unwrap().permissions().mode();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert_eq!(mode & 0o022, 0, "{name}: {mode:o} is group/other writable");
        assert_eq!(mode & 0o044, 0o044, "{name}: {mode:o} lost read access");
        seen.push(name);
    }
    assert!(seen.iter().any(|n| n == "playlist.m3u8"), "{seen:?}");
    assert!(
        seen.iter().filter(|n| n.ends_with(".ts")).count() >= 2,
        "{seen:?}"
    );
}

#[test]
fn trailing_separator_or_dot_does_not_look_through_a_symlink() {
    let root = scratch("slash");
    let real = private_dir(&root, "real");
    let link = root.join("link");
    symlink(&real, &link).unwrap();
    for suffix in ["/", "/."] {
        let mut s = link.as_os_str().to_os_string();
        s.push(suffix);
        let err = HlsPublisher::with_config(config(Path::new(&s)))
            .err()
            .expect("refused");
        assert!(
            matches!(err, HlsError::UntrustedOutputDir { .. }),
            "{suffix}: {err}"
        );
    }
}

#[test]
fn operations_stay_pinned_to_the_validated_directory() {
    let root = scratch("pin");
    let d = root.join("out");
    let mut p = HlsPublisher::with_config(config(&d)).unwrap();
    p.push_ts(&ts_packets(1)).unwrap();
    // Swap the pathname for a different directory.
    let moved = root.join("moved");
    std::fs::rename(&d, &moved).unwrap();
    let decoy = private_dir(&root, "out");
    p.push_ts(&ts_packets(1)).unwrap();
    p.cut_segment().unwrap();
    assert!(moved.join("playlist.m3u8").is_file());
    assert!(moved.join("segment_00000.ts").is_file());
    assert_eq!(std::fs::read_dir(&decoy).unwrap().count(), 0);
    // The HTTP segment read serves from the original directory too.
    #[cfg(feature = "serve")]
    {
        use std::io::{Read, Write};
        let addr = p.local_addr().unwrap();
        let mut sock = std::net::TcpStream::connect(addr).unwrap();
        sock.write_all(b"GET /segment_00000.ts HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = Vec::new();
        sock.read_to_end(&mut resp).unwrap();
        assert!(
            resp.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&resp[..40.min(resp.len())])
        );
    }
}

/// The response to a GET of `path`, the connection closed after it.
#[cfg(feature = "serve")]
fn response_to(addr: std::net::SocketAddr, path: &str) -> String {
    use std::io::{Read, Write};
    let mut sock = std::net::TcpStream::connect(addr).unwrap();
    sock.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .unwrap();
    let mut resp = Vec::new();
    sock.read_to_end(&mut resp).unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

#[cfg(feature = "serve")]
fn status_of(addr: std::net::SocketAddr, path: &str) -> String {
    let resp = response_to(addr, path);
    resp.lines().next().unwrap_or_default().to_owned()
}

#[cfg(feature = "serve")]
#[test]
fn a_segment_the_server_cannot_open_answers_503_and_a_missing_one_404() {
    let root = scratch("unopenable");
    let d = root.join("out");
    let mut p = HlsPublisher::with_config(config(&d)).unwrap();
    p.push_ts(&ts_packets(1)).unwrap();
    p.cut_segment().unwrap();
    p.push_ts(&ts_packets(1)).unwrap();
    p.cut_segment().unwrap();
    let addr = p.local_addr().unwrap();
    std::fs::remove_file(d.join("segment_00001.ts")).unwrap();
    assert_eq!(
        status_of(addr, "/segment_00001.ts"),
        "HTTP/1.1 404 Not Found"
    );
    // A 404 would tell a player the segment is gone; it is not.
    let locked = d.join("segment_00000.ts");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&locked).is_ok() {
        eprintln!("the 503 is not checked: this user reads a file of mode 0");
        return; // running as a user the mode does not bind
    }
    assert_eq!(
        status_of(addr, "/segment_00000.ts"),
        "HTTP/1.1 503 Service Unavailable"
    );
    let resp = response_to(addr, "/segment_00000.ts").to_ascii_lowercase();
    assert!(resp.contains("cache-control: no-cache\r\n"), "{resp}");
    assert!(!resp.contains("max-age"), "{resp}");
}
