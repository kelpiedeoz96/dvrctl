//! dvrctl: manage Dahua DVR/NVR devices from Linux.

pub mod config;
pub mod dahua;
pub mod digest;
pub mod discover;
pub mod endpoint;
pub mod go2rtc;
pub mod net;
pub mod onvif;
pub mod p2p;
pub mod probe;
pub mod rtsp;
pub mod secrets;

/// Random bytes from /dev/urandom; falls back to time + pid if it can't be read.
/// Used for nonces and message IDs, not for cryptographic keys.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    use std::io::Read;
    let mut buf = [0u8; N];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !ok {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = (t ^ ((std::process::id() as u128) << 64)).to_le_bytes();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = seed[i % seed.len()].wrapping_add(i as u8);
        }
    }
    buf
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh, empty temp dir (never the user's ~/.config).
    pub fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dvrctl-unit-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
