//! Large journals' extents against real `mke2fs` (#65).
//!
//! `mke2fs` allocates the journal through `ext2fs_fallocate`: extents of up
//! to 32768 blocks, and when a fifth is inserted the inode's root splits and
//! the leaf goes one block before the first extent. The goldens' journals
//! are at most 8192 blocks and never showed it. Here 64 GiB (a 512 MiB
//! journal, four extents), 200 GiB (1 GiB, eight and a leaf) and 200 GiB with
//! fast_commit (nine) are formatted by both, and the reserved inodes' block
//! maps and counts as `debugfs` prints them, and the journal's `i_block`
//! byte for byte, must agree; `e2fsck -fn` must find ours clean.
//!
//! Formatted lazily on sparse files, so the inode tables are not written.
//! Needs `mke2fs`, `debugfs` and `e2fsck` on the host; without them the
//! test says so and passes.

#![cfg(feature = "std")]

use std::path::Path;
use std::process::Command;

use mkfs_ext4::device::FileDevice;
use mkfs_ext4::format::format;
use mkfs_ext4::params::{E2fsprogs, Params, Profile};

const GIB: u64 = 1024 * 1024 * 1024;

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-V").output().is_ok()
}

fn debugfs(img: &Path, request: &str) -> String {
    let out = Command::new("debugfs").arg("-R").arg(request).arg(img).output().unwrap();
    assert!(out.status.success(), "debugfs {request}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The journal's extent tree, and each reserved inode's block count and
/// block map.
fn maps(img: &Path) -> Vec<String> {
    let mut out: Vec<String> = debugfs(img, "ex <8>")
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    // i_block byte for byte: a split root keeps its old extents past the
    // index entry.
    out.extend(debugfs(img, "inode_dump -b <8>").lines().map(|l| format!("i_block {l}")));
    for ino in [2, 7, 8, 11, 12] {
        let stat = debugfs(img, &format!("stat <{ino}>"));
        let mut map = false;
        for line in stat.lines() {
            if let Some(i) = line.find("Blockcount:") {
                out.push(format!("{ino}: {}", &line[i..]));
            }
            if line.starts_with("EXTENTS:") || line.starts_with("BLOCKS:") {
                map = true;
                continue;
            }
            if map && !line.trim().is_empty() {
                out.push(format!("{ino}: {}", line.trim()));
            }
        }
    }
    out
}


/// The release of the host's `mke2fs`, so ours formats as it does where
/// releases differ (#28).
fn host_release() -> E2fsprogs {
    let out = Command::new("mke2fs").arg("-V").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    E2fsprogs::parse(&text).unwrap_or_default()
}

#[tokio::test]
async fn large_journals_are_laid_out_as_mke2fs_lays_them_out() {
    if !(have("mke2fs") && have("e2fsck") && have("debugfs")) {
        eprintln!("e2fsprogs not found: skipping the journal extent differential test");
        return;
    }
    for (size, features) in [(64 * GIB, None), (200 * GIB, None), (200 * GIB, Some("fast_commit"))] {
        let name = format!("{} GiB -O {features:?}", size / GIB);
        let tmp = tempfile::tempdir().unwrap();
        let ours = tmp.path().join("ours.img");
        let theirs = tmp.path().join("mke2fs.img");

        std::fs::File::create(&theirs).unwrap().set_len(size).unwrap();
        let mut cmd = Command::new("mke2fs");
        cmd.args(["-F", "-q", "-t", "ext4", "-E", "lazy_itable_init=1,lazy_journal_init=1"]);
        if let Some(f) = features {
            cmd.args(["-O", f]);
        }
        let out = cmd.arg(&theirs).output().unwrap();
        assert!(out.status.success(), "{name}: mke2fs: {}", String::from_utf8_lossy(&out.stderr));

        let dev = FileDevice::create(&ours, size).await.unwrap();
        let mut params = Params::new(Profile::Ext4)
            .lazy_itable_init(true)
            .zeroed_medium(true)
            .e2fsprogs(host_release());
        if let Some(f) = features {
            params = params.features(f);
        }
        format(&dev, &params).await.unwrap();
        drop(dev);

        assert_eq!(maps(&ours), maps(&theirs), "{name}: block maps differ from mke2fs");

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
