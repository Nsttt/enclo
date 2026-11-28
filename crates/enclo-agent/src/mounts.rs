//! What the shutdown decides about mounts, apart from the system calls that
//! carry it out: how to read the kernel's answer to an unmount, which mounts
//! a workload left behind, and when the writable disk may be called clean.
//!
//! None of it touches the kernel, so it is compiled and tested on every
//! host. `guest.rs` and `sys.rs` supply the calls.

// The agent proper is built for Linux only. On another host this module is
// compiled for its tests and the binary uses none of it.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::io;

/// An error of the operating system with the call that failed in front of
/// it. The kind is kept, and [`Tried::of`] reads it. The number is not:
/// an error built this way answers `None` to `raw_os_error`.
pub fn described(what: &str, err: &io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{what}: {err}"))
}

/// What one try at an unmount came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tried {
    /// The mount is gone.
    Done,
    /// Nothing was mounted there, or the directory does not exist. The
    /// boot may have failed before it got that far, and a workload may have
    /// unmounted one of its own kernel filesystems.
    NotMounted,
    /// Something still uses the mount. A process that is gone can leave its
    /// last open file to be closed a moment later, so this is worth another
    /// try.
    Busy,
    Failed,
}

impl Tried {
    /// Reads the result of `sys::umount`, which is made by [`described`].
    /// EBUSY, EINVAL and ENOENT are told apart by their kinds, since the
    /// numbers do not survive the description.
    pub fn of(result: &io::Result<()>) -> Tried {
        match result.as_ref().map_err(io::Error::kind) {
            Ok(()) => Tried::Done,
            Err(io::ErrorKind::ResourceBusy) => Tried::Busy,
            Err(io::ErrorKind::InvalidInput | io::ErrorKind::NotFound) => Tried::NotMounted,
            Err(_) => Tried::Failed,
        }
    }
}

/// The mount point of one line of `/proc/self/mountinfo`, with the kernel's
/// octal escapes for space, tab, newline and backslash undone. It is bytes,
/// because a workload may name a directory anything.
fn mount_point(line: &[u8]) -> Option<Vec<u8>> {
    let field = line.split(|&b| b == b' ').nth(4)?;
    let mut path = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&byte, after)) = rest.split_first() {
        let octal = |digits: &[u8]| {
            digits.iter().try_fold(0u32, |value, &d| {
                matches!(d, b'0'..=b'7').then(|| value * 8 + u32::from(d - b'0'))
            })
        };
        match after.get(..3).and_then(octal) {
            Some(value) if byte == b'\\' && value <= 0xff => {
                path.push(value as u8);
                rest = &after[3..];
            }
            _ => {
                path.push(byte);
                rest = after;
            }
        }
    }
    Some(path)
}

/// What has to be detached before the mount at `root` can be unmounted,
/// read from the text of `/proc/self/mountinfo`, in the order to do it.
///
/// That is every mount below `root`: the kernel filesystems the agent bound
/// there, and whatever a command mounted, which outlives its processes and
/// would keep the root busy.
///
/// An unmount names a path, and a path leads to the topmost mount on each
/// directory it crosses. A command can mount over its own root, which hides
/// everything below from a path. So `root` comes first, once for every
/// mount stacked on the one the agent made there. The rest follow with the
/// shallowest first: a detach takes what is mounted below along, and the
/// entries for those then find nothing, which is fine.
pub fn in_the_way(mountinfo: &[u8], root: &str) -> Vec<Vec<u8>> {
    let root = root.as_bytes();
    let mut below = Vec::new();
    let mut stacked = 0usize;
    for line in mountinfo.split(|&b| b == b'\n') {
        let Some(point) = mount_point(line) else {
            continue;
        };
        if point == root {
            stacked += 1;
        } else if point
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with(b"/"))
        {
            below.push(point);
        }
    }
    let depth = |path: &Vec<u8>| path.iter().filter(|&&b| b == b'/').count();
    // Stable, so two mounts on one directory keep their two entries.
    below.sort_by_key(depth);
    let mut order = vec![root.to_vec(); stacked.saturating_sub(1)];
    order.append(&mut below);
    order
}

/// The kernel calls the last part of a shutdown makes, so that what it
/// decides from their answers can be tested without a kernel.
pub trait Kernel {
    /// Unmounts what is mounted on `target`, and fails if it is in use.
    /// Nothing mounted there is a success.
    fn unmount(&mut self, target: &str) -> io::Result<()>;
    /// Makes the filesystem mounted on `target` read-only.
    fn remount_read_only(&mut self, target: &str) -> io::Result<()>;
    /// Whether some filesystem still holds the writable disk's device,
    /// wherever it is mounted. An error means it could not be told.
    fn disk_in_use(&mut self) -> io::Result<bool>;
}

/// Unmounts the workload root and then the writable disk under it. Returns
/// whether the disk is left clean, and adds what went wrong to `problems`.
///
/// The disk is clean when its filesystem is unmounted, or read-only when it
/// could not be: either way its journal is flushed and nothing writes to it
/// again.
///
/// The overlay holds a mount of the writable disk of its own. While the
/// overlay is mounted, an unmount of `rw` succeeds and only takes the
/// directory away: the filesystem stays live, with its journal open, and
/// can no longer be reached to be made read-only. So `rw` is unmounted only
/// once the overlay is gone, and a success is then checked against the
/// device, which no filesystem may still hold.
pub fn release_disk(
    kernel: &mut impl Kernel,
    root: &str,
    rw: &str,
    problems: &mut Vec<String>,
) -> bool {
    let overlay_gone = kernel
        .unmount(root)
        .map_err(|e| problems.push(e.to_string()))
        .is_ok();
    if overlay_gone {
        match kernel.unmount(rw) {
            Ok(()) => match kernel.disk_in_use() {
                Ok(false) => return true,
                Ok(true) => {
                    problems.push(format!(
                        "the writable disk is still mounted after the unmount of {rw}"
                    ));
                    return false;
                }
                // Both unmounts succeeded, and there is no second opinion
                // to be had. The workload shares `/dev` and can remove the
                // device's node, which must not turn a clean shutdown into
                // one that is reported as unclean.
                Err(e) => {
                    problems.push(e.to_string());
                    return true;
                }
            },
            Err(e) => problems.push(e.to_string()),
        }
    }
    match kernel.remount_read_only(rw) {
        Ok(()) => {
            problems.push("the writable disk was made read-only instead".to_owned());
            true
        }
        Err(e) => {
            problems.push(e.to_string());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The numbers Linux and macOS share for these three.
    const ENOENT: i32 = 2;
    const EBUSY: i32 = 16;
    const EINVAL: i32 = 22;
    const EPERM: i32 = 1;

    /// An error the way `sys::umount` makes one.
    fn umount_error(errno: i32) -> io::Result<()> {
        Err(described(
            "umount /run/enclo/root",
            &io::Error::from_raw_os_error(errno),
        ))
    }

    #[test]
    fn a_described_error_is_still_recognised() {
        // The number is gone, which is why nothing may ask for it.
        assert_eq!(umount_error(EBUSY).unwrap_err().raw_os_error(), None);

        assert_eq!(Tried::of(&Ok(())), Tried::Done);
        assert_eq!(Tried::of(&umount_error(EBUSY)), Tried::Busy);
        assert_eq!(Tried::of(&umount_error(EINVAL)), Tried::NotMounted);
        assert_eq!(Tried::of(&umount_error(ENOENT)), Tried::NotMounted);
        assert_eq!(Tried::of(&umount_error(EPERM)), Tried::Failed);

        let text = umount_error(EBUSY).unwrap_err().to_string();
        assert!(text.starts_with("umount /run/enclo/root: "), "{text}");
    }

    const ROOT: &str = "/run/enclo/root";

    /// A guest after `mount -t tmpfs none /mnt` and a few more.
    const MOUNTINFO: &str = "\
21 1 254:0 / / ro,relatime shared:1 - erofs /dev/root ro
22 21 0:6 / /dev rw,relatime shared:2 - devtmpfs devtmpfs rw
23 21 0:27 / /proc rw,relatime shared:5 - proc proc rw
35 21 0:30 / /run rw,nosuid,nodev,relatime shared:8 - tmpfs tmpfs rw,mode=755
36 35 254:16 / /run/enclo/lower ro,relatime shared:9 - erofs /dev/vdb ro
37 35 254:32 / /run/enclo/rw rw,relatime shared:10 - ext4 /dev/vdc rw,errors=remount-ro
41 35 0:31 / /run/enclo/root rw,relatime shared:11 - overlay overlay rw,lowerdir=/run/enclo/lower
42 41 0:6 / /run/enclo/root/dev rw,relatime shared:2 - devtmpfs devtmpfs rw
43 42 0:28 / /run/enclo/root/dev/pts rw,relatime shared:3 - devpts devpts rw
45 41 0:27 / /run/enclo/root/proc rw,relatime shared:5 - proc proc rw
46 41 0:23 / /run/enclo/root/sys rw,relatime shared:6 - sysfs sysfs rw
50 41 0:40 / /run/enclo/root/mnt rw,relatime shared:12 - tmpfs none rw
51 50 0:41 / /run/enclo/root/mnt/a\\040b/c rw,relatime shared:13 - tmpfs none rw
52 41 0:42 / /run/enclo/rootless rw,relatime shared:14 - tmpfs none rw
";

    fn listed(mountinfo: &str) -> Vec<String> {
        in_the_way(mountinfo.as_bytes(), ROOT)
            .into_iter()
            .map(|path| String::from_utf8(path).unwrap())
            .collect()
    }

    #[test]
    fn everything_below_the_root_is_listed_shallowest_first() {
        assert_eq!(
            listed(MOUNTINFO),
            [
                "/run/enclo/root/dev",
                "/run/enclo/root/proc",
                "/run/enclo/root/sys",
                "/run/enclo/root/mnt",
                "/run/enclo/root/dev/pts",
                // The escape for a space is undone.
                "/run/enclo/root/mnt/a b/c",
            ]
        );
        // Not the root itself, not its siblings, and not a directory whose
        // name merely starts the same way.
        let all = listed(MOUNTINFO);
        assert!(!all.iter().any(|p| p == ROOT || p.contains("rootless")));
        assert!(
            !all.iter()
                .any(|p| p.ends_with("/rw") || p.ends_with("/lower"))
        );
    }

    #[test]
    fn mounts_stacked_on_the_root_come_off_before_what_they_hide() {
        // `mount -t tmpfs none /` twice, from inside the root.
        let stacked = format!(
            "{MOUNTINFO}\
             60 41 0:50 / /run/enclo/root rw,relatime - tmpfs none rw\n\
             61 60 0:51 / /run/enclo/root rw,relatime - tmpfs none rw\n\
             62 61 0:52 / /run/enclo/root/tmp rw,relatime - tmpfs none rw\n"
        );
        let all = listed(&stacked);
        // Two on top of the overlay, first of all, because no path reaches
        // below them. The overlay itself is left for the unmount that is
        // checked.
        assert_eq!(all[..2], [ROOT, ROOT]);
        assert_eq!(all.iter().filter(|p| *p == ROOT).count(), 2);
        assert!(all.contains(&"/run/enclo/root/tmp".to_owned()));
        assert!(all.contains(&"/run/enclo/root/mnt".to_owned()));
        // Two mounts on one directory are two entries.
        let twice =
            format!("{MOUNTINFO}63 41 0:53 / /run/enclo/root/mnt rw,relatime - tmpfs none rw\n");
        let all = listed(&twice);
        assert_eq!(
            all.iter().filter(|p| *p == "/run/enclo/root/mnt").count(),
            2
        );
    }

    #[test]
    fn a_listing_that_is_not_one_lists_nothing() {
        assert!(listed("").is_empty());
        assert!(listed("garbage\n\n1 2 3\n").is_empty());
        // A backslash that starts no escape is kept as it is.
        let odd = "50 41 0:40 / /run/enclo/root/a\\b\\9 rw - tmpfs none rw\n";
        assert_eq!(listed(odd), ["/run/enclo/root/a\\b\\9"]);
    }

    /// A kernel with one overlay on one writable disk, as far as the
    /// shutdown can tell them apart.
    #[derive(Default)]
    struct Guest {
        /// Something keeps the overlay busy: a mount inside it that could
        /// not be detached, or a process that survived SIGKILL.
        overlay_busy: bool,
        /// A file on the disk is still open for writing.
        written_to: bool,
        /// The device's node is gone.
        no_device: bool,
        overlay_mounted: bool,
        rw_mounted: bool,
        /// Whether the directory still leads to the filesystem.
        rw_reachable: bool,
        read_only: bool,
        calls: Vec<String>,
    }

    fn guest() -> Guest {
        Guest {
            overlay_mounted: true,
            rw_mounted: true,
            rw_reachable: true,
            ..Guest::default()
        }
    }

    const RW: &str = "/run/enclo/rw";

    fn busy(what: &str) -> io::Error {
        described(what, &io::Error::from_raw_os_error(EBUSY))
    }

    impl Kernel for Guest {
        fn unmount(&mut self, target: &str) -> io::Result<()> {
            self.calls.push(format!("unmount {target}"));
            if target == ROOT {
                if self.overlay_busy {
                    return Err(busy("umount /run/enclo/root"));
                }
                self.overlay_mounted = false;
                // The overlay's own mount of the disk goes with it.
                self.rw_mounted = self.rw_reachable;
            } else {
                // The kernel takes the directory's mount away whether or
                // not the overlay still holds the filesystem.
                self.rw_reachable = false;
                self.rw_mounted = self.overlay_mounted;
            }
            Ok(())
        }

        fn remount_read_only(&mut self, target: &str) -> io::Result<()> {
            self.calls.push(format!("read-only {target}"));
            if !self.rw_reachable {
                return Err(described(
                    "remount /run/enclo/rw read-only",
                    &io::Error::from_raw_os_error(EINVAL),
                ));
            }
            if self.written_to {
                return Err(busy("remount /run/enclo/rw read-only"));
            }
            self.read_only = true;
            Ok(())
        }

        fn disk_in_use(&mut self) -> io::Result<bool> {
            self.calls.push("device".to_owned());
            if self.no_device {
                return Err(io::Error::from_raw_os_error(ENOENT));
            }
            Ok(self.rw_mounted)
        }
    }

    /// Whether the disk is in fact as a clean report promises.
    fn really_clean(guest: &Guest) -> bool {
        !guest.rw_mounted || guest.read_only
    }

    #[test]
    fn a_shutdown_with_nothing_in_its_way_unmounts_both_and_checks_the_device() {
        let mut guest = guest();
        let mut problems = Vec::new();
        assert!(release_disk(&mut guest, ROOT, RW, &mut problems));
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!guest.rw_mounted && !guest.overlay_mounted);
        assert_eq!(
            guest.calls,
            ["unmount /run/enclo/root", "unmount /run/enclo/rw", "device"]
        );
    }

    #[test]
    fn a_busy_overlay_leaves_the_disk_mounted_and_it_is_made_read_only() {
        let mut guest = guest();
        guest.overlay_busy = true;
        let mut problems = Vec::new();
        let clean = release_disk(&mut guest, ROOT, RW, &mut problems);
        // The unmount of the disk's directory would have succeeded and
        // proved nothing, so it is never made.
        assert_eq!(
            guest.calls,
            ["unmount /run/enclo/root", "read-only /run/enclo/rw"]
        );
        assert!(clean && really_clean(&guest));
        assert!(guest.rw_mounted && guest.read_only);
        assert!(
            problems[0].contains("umount /run/enclo/root"),
            "{problems:?}"
        );
        assert_eq!(problems[1], "the writable disk was made read-only instead");
    }

    #[test]
    fn a_disk_that_can_be_neither_unmounted_nor_made_read_only_is_not_clean() {
        let mut guest = guest();
        guest.overlay_busy = true;
        guest.written_to = true;
        let mut problems = Vec::new();
        assert!(!release_disk(&mut guest, ROOT, RW, &mut problems));
        assert!(!really_clean(&guest));
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[1].contains("read-only"), "{problems:?}");
    }

    #[test]
    fn an_unmount_that_left_the_filesystem_live_is_not_taken_for_clean() {
        // The overlay reported gone while something still holds the disk,
        // which the unmount of its directory cannot show.
        struct Held(Guest);
        impl Kernel for Held {
            fn unmount(&mut self, target: &str) -> io::Result<()> {
                self.0.unmount(target)?;
                self.0.rw_mounted = true;
                Ok(())
            }
            fn remount_read_only(&mut self, target: &str) -> io::Result<()> {
                self.0.remount_read_only(target)
            }
            fn disk_in_use(&mut self) -> io::Result<bool> {
                self.0.disk_in_use()
            }
        }
        let mut held = Held(guest());
        let mut problems = Vec::new();
        assert!(!release_disk(&mut held, ROOT, RW, &mut problems));
        assert!(!really_clean(&held.0));
        assert!(problems[0].contains("still mounted"), "{problems:?}");
    }

    #[test]
    fn a_device_that_cannot_be_asked_does_not_turn_two_unmounts_unclean() {
        let mut guest = guest();
        guest.no_device = true;
        let mut problems = Vec::new();
        assert!(release_disk(&mut guest, ROOT, RW, &mut problems));
        assert!(really_clean(&guest));
        // It is said all the same.
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    #[test]
    fn a_boot_that_failed_before_the_disk_was_mounted_shuts_down_clean() {
        // Nothing is mounted, and the unmounts of nothing succeed.
        let mut guest = Guest::default();
        let mut problems = Vec::new();
        assert!(release_disk(&mut guest, ROOT, RW, &mut problems));
        assert!(problems.is_empty(), "{problems:?}");
    }
}
