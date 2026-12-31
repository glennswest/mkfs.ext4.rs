//! Inode 7 of a filesystem too small to reserve descriptor blocks, against
//! real `mke2fs` (#88).
//!
//! `mke2fs` sets `resize_inode` on it all the same and makes the inode with
//! its double indirect block, which points at nothing. The kernel checks for
//! exactly that when it grows the filesystem past the descriptor blocks it
//! has (`ext4_convert_meta_bg`); an empty inode 7 is "corrupted/inconsistent
//! resize inode" there.
//!
//! Needs `mke2fs`, `debugfs` and `e2fsck` on the host, and nothing else.
//! Without them the test says so and passes.

#![cfg(feature = "std")]

use std::path::Path;
use std::process::Command;

use mkfs_ext4::device::{BlockDevice, FileDevice};
use mkfs_ext4::format::format;
use mkfs_ext4::params::{Params, Profile};

const MIB: u64 = 1024 * 1024;

fn run(tool: &str, args: &[&str], image: &Path) -> (i32, String) {
    let out = Command::new(tool).args(args).arg(image).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The number after each of these in `debugfs stat <7>`.
fn inode_7(image: &Path) -> Vec<(&'static str, String)> {
    let (_, text) = run("debugfs", &["-R", "stat <7>"], image);
    ["Type:", "Mode:", "Size:", "Links:", "Blockcount:", "Size of extra inode fields:", "(DIND):", "TOTAL:"]
        .into_iter()
        .map(|name| {
            let value = text
                .split_once(name)
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or_else(|| panic!("no {name} in\n{text}"));
            (name, value.to_string())
        })
        .collect()
}

#[tokio::test]
async fn a_tiny_filesystem_has_the_resize_inode_mke2fs_makes() {
    if !["mke2fs", "debugfs", "e2fsck"]
        .iter()
        .all(|tool| Command::new(tool).arg("-V").output().is_ok())
    {
        eprintln!("mke2fs / debugfs / e2fsck not found: skipping the e2fsprogs differential test");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    for (profile, name) in [(Profile::Ext4, "ext4"), (Profile::Ext2, "ext2")] {
        for mib in [1u64, 4, 8, 16] {
            let ours = tmp.path().join("ours.img");
            let theirs = tmp.path().join("theirs.img");
            let dev = FileDevice::create(&ours, mib * MIB).await.unwrap();
            format(&dev, &Params::new(profile).block_size(4096)).await.unwrap();
            dev.flush().await.unwrap();
            drop(dev);
            std::fs::File::create(&theirs).unwrap().set_len(mib * MIB).unwrap();
            let (code, text) = run("mke2fs", &["-q", "-F", "-t", name, "-b", "4096"], &theirs);
            assert_eq!(code, 0, "{text}");
            assert_eq!(inode_7(&ours), inode_7(&theirs), "{name}, {mib} MiB");
            let (code, text) = run("e2fsck", &["-fn"], &ours);
            assert_eq!(code, 0, "{name}, {mib} MiB:\n{text}");
            std::fs::remove_file(&ours).unwrap();
            std::fs::remove_file(&theirs).unwrap();
        }
    }
}
