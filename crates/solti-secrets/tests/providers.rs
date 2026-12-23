//! Local credential contracts and rotation.

use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{PermissionsExt, symlink},
};

use solti_secrets::{Env, File, MAX_SECRET_BYTES, Provider, Secret};

#[test]
fn constructors_preserve_spaces_and_hide_sensitive_text() {
    let value = Secret::new(" secret ").unwrap();
    assert_eq!(value.expose(), " secret ");
    assert_eq!(format!("{value:?}"), "Secret([REDACTED])");
    assert!(Secret::new("x".repeat(MAX_SECRET_BYTES)).is_ok());
    assert_eq!(
        Secret::new("x".repeat(MAX_SECRET_BYTES + 1))
            .unwrap_err()
            .kind(),
        ErrorKind::FileTooLarge
    );
    for text in ["", "  ", "x\n", "x\r", "a\0b", "sensitive\nline"] {
        let error = Secret::new(text).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(!format!("{error:?}").contains("sensitive"));
    }
}

#[tokio::test]
async fn rotation_and_file_boundaries_are_checked_on_each_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private-credential");
    let store = File::new(&path);
    assert!(!format!("{store:?}").contains("private-credential"));
    let put = |bytes: &[u8], mode| {
        let replacement = dir.path().join("new");
        fs::write(&replacement, bytes).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(mode)).unwrap();
        fs::rename(replacement, &path).unwrap();
    };
    put(b"first\r\n", 0o600);
    assert_eq!(store.load().await.unwrap().expose(), "first");
    put(b"rotated\n", 0o640);
    assert_eq!(store.load().await.unwrap().expose(), "rotated");
    for data in [b"two\n\n".as_slice(), b"\xff", b"x\r", b""] {
        put(data, 0o600);
        assert_eq!(
            store.load().await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    put(&vec![b'x'; MAX_SECRET_BYTES + 1], 0o600);
    assert_eq!(
        store.load().await.unwrap_err().kind(),
        ErrorKind::FileTooLarge
    );
    for mode in [0o620, 0o644] {
        put(b"hidden", mode);
        assert_eq!(
            store.load().await.unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }
    put(b"safe", 0o600);
    let alias = dir.path().join("link");
    symlink(&path, &alias).unwrap();
    assert!(File::new(alias).load().await.is_err());
    assert!(File::new(dir.path()).load().await.is_err());
}

#[tokio::test]
async fn environment_is_host_bound_and_never_modified() {
    for name in ["", "APP=bad", "APP\0TOKEN"] {
        assert_eq!(
            Env::new(name).load().await.unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
    // Cargo supplies this public value to the test process.
    let source = Env::new("CARGO_PKG_NAME");
    assert!(!format!("{source:?}").contains("CARGO_PKG_NAME"));
    assert_eq!(
        source.load().await.unwrap().expose(),
        env!("CARGO_PKG_NAME")
    );
}

#[tokio::test]
async fn custom_provider_preserves_its_own_error() {
    struct Denied;
    impl Provider for Denied {
        type Error = u32;
        async fn load(&self) -> Result<Secret, u32> {
            Err(403)
        }
    }
    assert_eq!(Denied.load().await.unwrap_err(), 403);
}
