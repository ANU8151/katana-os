use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// Stop all processes in a cgroup v2 workload subtree and remove its directories.
pub fn remove_workload(path: &Path) -> io::Result<()> {
    let events = match fs::read_to_string(path.join("cgroup.events")) {
        Ok(events) => events,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.try_exists()? => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    if events.lines().any(|line| line == "populated 1") {
        let killed = OpenOptions::new()
            .write(true)
            .open(path.join("cgroup.kill"))
            .and_then(|mut control| control.write_all(b"1"));
        match killed {
            Err(error) if error.kind() == io::ErrorKind::NotFound && !path.try_exists()? => {
                return Ok(());
            }
            result => result?,
        }
    }

    // cgroup.kill delivers SIGKILL asynchronously. A dying process can keep
    // a child cgroup busy until it exits.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match remove_empty_tree(path) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ResourceBusy | io::ErrorKind::DirectoryNotEmpty
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

fn remove_empty_tree(path: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => remove_empty_tree(&entry.path())?,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    // The kernel removes control files when the directory is removed.
    match fs::remove_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
