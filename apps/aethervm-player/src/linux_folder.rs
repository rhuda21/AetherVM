//! Makes older Linux systems show the shared folder by themselves, if they start without firmware.
//!
//! Debian, Ubuntu and their relatives start with a ramdisk that runs scripts from certain folders.
//! One more there leaves a note for systemd in memory. Nothing on the machine's disk is changed.

use crate::ramdisk;

/// The ramdisk's own list of scripts to run once the disk is there
const LAST_SCRIPTS: &str = "/scripts/init-bottom/ORDER";
/// Loads the driver, which would otherwise often come too late
pub const DRIVER: &str = "modprobe@9pnet_virtio.service";
const SCRIPT: &str = "conf/aethervm-folder";

/// Adds this to the ramdisk. Others than those ignore it.
pub fn add_to_start(initrd: &mut Vec<u8>, tag: &str, place: &str, options: &str) {
    let hook = format!("[ ! -f {LAST_SCRIPTS} ] || echo '. /{SCRIPT}' >> {LAST_SCRIPTS}\n");
    // Systemd wants the unit to have the name of its place. This folder is for changes until the
    // next start, and unlike the usual one does not make others believe that systemd runs.
    let unit = place.trim_start_matches('/').replace('/', "-") + ".mount";
    let script = format!(
        "units=/run/systemd/system.control\n\
         mkdir -p $units/multi-user.target.wants\n\
         cat > $units/{unit} <<'END'\n\
         [Unit]\n\
         Description=Folder shared by AetherVM\n\
         Wants={DRIVER}\n\
         After={DRIVER}\n\
         [Mount]\n\
         What={tag}\n\
         Where={place}\n\
         Type=9p\n\
         Options={options}\n\
         END\n\
         ln -s ../{unit} $units/multi-user.target.wants/{unit}\n"
    );
    initrd.resize(initrd.len().next_multiple_of(4), 0);
    initrd.extend(ramdisk::archive(&[
        ("conf/conf.d/aethervm-folder", hook.as_bytes()),
        (SCRIPT, script.as_bytes()),
    ]));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_addition_follows_the_ramdisk() {
        let mut initrd = vec![1, 2, 3, 4, 5];
        add_to_start(&mut initrd, "shared", "/mnt/shared", "trans=virtio");
        assert_eq!(initrd[..8], [1, 2, 3, 4, 5, 0, 0, 0]);
        assert!(initrd[8..].starts_with(b"070701"));
        let text = String::from_utf8_lossy(&initrd);
        assert!(text.contains("cat > $units/mnt-shared.mount <<'END'\n[Unit]\n"));
        assert!(text.contains("\nWhere=/mnt/shared\n"));
    }
}
