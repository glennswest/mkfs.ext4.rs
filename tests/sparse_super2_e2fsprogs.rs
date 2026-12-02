//! `-O sparse_super2` against real `mke2fs` and `e2fsck` (#23).
//!
//! The flag used to be set with `s_backup_bgs = [0, 0]` while the layout
//! still put backups in groups 1 and every power of 3, 5 and 7. Here the
//! same size is formatted by us and by `mke2fs -O sparse_super2`: the backup
//! groups, every superblock / descriptor / reserved GDT placement `dumpe2fs`
//! prints, and a clean `e2fsck -fn` must all agree.
//!
//! Needs `mke2fs`, `dumpe2fs` and `e2fsck` on the host; without them the test
//! says so and passes.

#![cfg(feature = "std")]

use std::path::Path;
use std::process::Command;

use mkfs_ext4::device::FileDevice;
use mkfs_ext4::format::format;
use mkfs_ext4::fs::Filesystem;
use mkfs_ext4::fsck::{check, FsckOptions};
use mkfs_ext4::params::{E2fsprogs, Params, Profile};

const MIB: u64 = 1024 * 1024;

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-V").output().is_ok()
}

/// The lines of `dumpe2fs` that say where superblocks and descriptor tables
/// live, and the `Backup block groups` header.
fn placement(img: &Path) -> Vec<String> {
    let out = Command::new("dumpe2fs").arg(img).output().unwrap();
    assert!(out.status.success(), "dumpe2fs: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| {
            l.starts_with("Backup block groups")
                || l.starts_with("Reserved GDT blocks")
                || l.contains("superblock at")
                || l.starts_with("Group ") && l.contains(": (Blocks")
        })
        .map(|l| match l.find(" csum ") {
            // The descriptor checksum covers the UUID; keep the group bounds.
            Some(i) => l[..i].to_string(),
            None => l.to_string(),
        })
        .collect()
}


/// The release of the host's `mke2fs`, so ours formats as it does where
/// releases differ (#28).
fn host_release() -> E2fsprogs {
    let out = Command::new("mke2fs").arg("-V").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    E2fsprogs::parse(&text).unwrap_or_default()
}

#[tokio::test]
async fn sparse_super2_places_backups_as_mke2fs_does() {
    if !(have("mke2fs") && have("e2fsck")) || Command::new("dumpe2fs").arg("-V").output().is_err() {
        eprintln!("e2fsprogs not found: skipping the sparse_super2 differential test");
        return;
    }
    // 1 MiB: one group (no backup at all). 16 MiB at 1 KiB blocks: two
    // groups. 64 MiB: eight. 1 GiB and 8 GiB at 4 KiB blocks: 8 and 64.
    for size in [MIB, 16 * MIB, 64 * MIB, 1024 * MIB, 8192 * MIB] {
        let name = format!("{} MiB", size / MIB);
        let tmp = tempfile::tempdir().unwrap();
        let ours = tmp.path().join("ours.img");
        let theirs = tmp.path().join("mke2fs.img");

        let dev = FileDevice::create(&ours, size).await.unwrap();
        let params = Params::new(Profile::Ext4).features("sparse_super2").e2fsprogs(host_release());
        format(&dev, &params).await.unwrap();
        let fs = Filesystem::open(&dev).await.unwrap();
        let groups = fs.group_count();
        let expected = match groups {
            1 => [0, 0],
            2 => [0, 1],
            n => [1, n - 1],
        };
        assert_eq!(fs.superblock().backup_bgs, expected, "{name}");
        drop(fs);
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{name}: ours: {:?}", report.problems);
        drop(dev);

        std::fs::File::create(&theirs).unwrap().set_len(size).unwrap();
        let out = Command::new("mke2fs")
            .args(["-F", "-q", "-t", "ext4", "-O", "sparse_super2"])
            .arg(&theirs)
            .output()
            .unwrap();
        assert!(out.status.success(), "{name}: mke2fs: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(placement(&ours), placement(&theirs), "{name}: placement differs from mke2fs");

        let out = Command::new("e2fsck").arg("-fn").arg(&ours).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{name}: e2fsck -fn:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
