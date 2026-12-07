use super::*;

#[test]
fn resolves_v2_path_and_reads_live_stats_and_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("katana/demo/web");
    fs::create_dir_all(&path).unwrap();
    for (file, content) in [
        ("memory.current", "67108864\n"),
        ("memory.max", "max\n"),
        ("cpu.stat", "usage_usec 500000\nuser_usec 350000\n"),
        (
            "io.stat",
            "8:1 rbytes=100 wbytes=200 rios=5\n8:2 rbytes=25 wbytes=45\n",
        ),
    ] {
        fs::write(path.join(file), content).unwrap();
    }
    assert_eq!(
        unified_path(dir.path(), "0::/katana/demo/web\n"),
        Some(path.clone())
    );
    assert_eq!(unified_path(dir.path(), "0::/../../\n"), None);
    let stats = read_cgroup(&path, 128 * 1024 * 1024).unwrap();
    assert_eq!(stats.memory_current, 64 * 1024 * 1024);
    assert_eq!(stats.memory_limit, 128 * 1024 * 1024);
    assert_eq!(stats.cpu_usec, 500000);
    assert_eq!((stats.disk_read, stats.disk_write), (125, 245));
    assert_eq!(
        cpu_percent(250000, stats.cpu_usec, Duration::from_secs(1)),
        25.0
    );
    fs::write(path.join("memory.max"), "33554432\n").unwrap();
    assert_eq!(read_cgroup(&path, 0).unwrap().memory_limit, 33554432);
}
