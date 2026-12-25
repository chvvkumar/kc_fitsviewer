pub mod bench;
pub mod cache;
pub mod cull;
pub mod decode;
pub mod pipeline;
pub mod register;
pub mod settings;
pub mod single;
pub mod watch;
pub mod tree;
pub mod update;
pub mod version;

/// Test cleanup: removes a scratch folder, giving up after two seconds. On Windows the removal
/// can block for good while another thread still holds a handle inside the folder, which would
/// hang the whole test run. A folder left behind sits in the temp directory.
#[doc(hidden)]
pub fn remove_test_dir(dir: &std::path::Path) {
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        let _ = std::fs::remove_dir_all(dir);
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
}
