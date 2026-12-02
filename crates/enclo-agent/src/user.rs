//! Who a command runs as, and the environment the image gives it.
//!
//! An image names its own user in `/etc/enclo/user`, and its environment in
//! `/etc/enclo/env`, one `KEY=VALUE` a line. enclo's image names `user`,
//! which has passwordless sudo. An image that names nobody, such as one
//! pulled from a registry, runs its commands as root, as it always did.
//!
//! Everything here reads the workload's own files and parses them, so the
//! rules are tested on any host. The system calls that switch to an
//! account are in `exec.rs`.

use std::fs;
use std::io;
use std::path::Path;

/// The file that names the image's own user.
pub const USER_FILE: &str = "etc/enclo/user";
/// The file that holds the image's environment.
pub const ENV_FILE: &str = "etc/enclo/env";

/// A Linux account, as the workload's `/etc/passwd` and `/etc/group` say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    /// Every group it is in, its primary one first.
    pub groups: Vec<u32>,
    pub home: String,
}

impl Account {
    /// Root, whatever the workload's files say: the account a command runs
    /// as when the image names none, and the one that always exists.
    pub fn root() -> Account {
        Account {
            name: "root".to_owned(),
            uid: 0,
            gid: 0,
            groups: vec![0],
            home: "/root".to_owned(),
        }
    }
}

/// The name in the image's `/etc/enclo/user`, when it has one.
pub fn image_user(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join(USER_FILE)).ok()?;
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// The account `requested` names, or the image's own when it is empty.
pub fn resolve(root: &Path, requested: &str) -> io::Result<Account> {
    let name = match requested {
        "" => match image_user(root) {
            Some(name) => name,
            None => return Ok(Account::root()),
        },
        name => name.to_owned(),
    };
    if name == "root" || name == "0" {
        return Ok(Account::root());
    }
    let passwd = fs::read_to_string(root.join("etc/passwd")).unwrap_or_default();
    let group = fs::read_to_string(root.join("etc/group")).unwrap_or_default();
    lookup(&passwd, &group, &name).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("there is no user {name:?} in the sandbox's /etc/passwd"),
        )
    })
}

/// Finds `name`, a user name or a uid, in the text of `/etc/passwd`, with
/// the groups `/etc/group` lists it in.
pub fn lookup(passwd: &str, group: &str, name: &str) -> Option<Account> {
    let by_number = name.parse::<u32>().ok();
    let fields = passwd
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .filter(|fields| fields.len() >= 7)
        .find(|fields| match by_number {
            Some(uid) => fields[2].parse() == Ok(uid),
            None => fields[0] == name,
        });
    let Some(fields) = fields else {
        // A number nobody has is still an account, as it is to the kernel:
        // its own group, no other, and the root directory as its home.
        return by_number.map(|uid| Account {
            name: uid.to_string(),
            uid,
            gid: uid,
            groups: vec![uid],
            home: "/".to_owned(),
        });
    };
    let user = fields[0];
    let uid = fields[2].parse().ok()?;
    let gid = fields[3].parse().ok()?;
    let mut groups = vec![gid];
    for line in group.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 4 {
            continue;
        }
        let Ok(number) = fields[2].parse::<u32>() else {
            continue;
        };
        if fields[3].split(',').any(|member| member == user) && !groups.contains(&number) {
            groups.push(number);
        }
    }
    let home = match fields[5] {
        "" => "/",
        home => home,
    };
    Some(Account {
        name: user.to_owned(),
        uid,
        gid,
        groups,
        home: home.to_owned(),
    })
}

/// The image's environment, from `/etc/enclo/env`. Empty when it has none.
pub fn image_env(root: &Path) -> Vec<(String, String)> {
    fs::read_to_string(root.join(ENV_FILE))
        .map(|text| parse_env(&text))
        .unwrap_or_default()
}

/// `KEY=VALUE` lines. Blank lines and those starting with `#` are skipped,
/// and so is a line without `=` or with nothing before it. A value is taken
/// as it is: no quotes are removed and nothing is expanded.
pub fn parse_env(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
                          user:x:1000:1000:Linux User,,,:/home/user:/bin/bash\n\
                          nobody:x:65534:65534:nobody:/:/sbin/nologin\n";
    const GROUP: &str = "root:x:0:\nwheel:x:10:user\ndocker:x:999:other,user\n\
                         user:x:1000:\nbroken\n";

    #[test]
    fn a_user_has_its_primary_group_first_and_the_groups_that_list_it() {
        let account = lookup(PASSWD, GROUP, "user").unwrap();
        assert_eq!(account.uid, 1000);
        assert_eq!(account.gid, 1000);
        assert_eq!(account.groups, [1000, 10, 999]);
        assert_eq!(account.home, "/home/user");
    }

    #[test]
    fn a_uid_finds_its_user_and_an_unknown_one_is_still_an_account() {
        assert_eq!(lookup(PASSWD, GROUP, "1000").unwrap().name, "user");
        let stranger = lookup(PASSWD, GROUP, "4242").unwrap();
        assert_eq!((stranger.uid, stranger.gid), (4242, 4242));
        assert_eq!(stranger.home, "/");
        assert_eq!(lookup(PASSWD, GROUP, "nobody-here"), None);
    }

    #[test]
    fn an_image_without_a_user_runs_as_root() {
        let dir = std::env::temp_dir().join(format!("enclo-user-{}", std::process::id()));
        fs::create_dir_all(dir.join("etc/enclo")).unwrap();
        fs::write(dir.join("etc/passwd"), PASSWD).unwrap();
        fs::write(dir.join("etc/group"), GROUP).unwrap();
        assert_eq!(resolve(&dir, "").unwrap(), Account::root());
        fs::write(dir.join(USER_FILE), "user\n").unwrap();
        assert_eq!(resolve(&dir, "").unwrap().uid, 1000);
        assert_eq!(resolve(&dir, "root").unwrap(), Account::root());
        let missing = resolve(&dir, "ghost").unwrap_err();
        assert!(missing.to_string().contains("\"ghost\""), "{missing}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_environment_file_keeps_values_as_they_are() {
        let env = parse_env("# comment\n\nLANG=en_US.UTF-8\n PATH=/a:/b \nA=b=c\n=x\nnoequals\n");
        assert_eq!(
            env,
            [
                ("LANG".to_owned(), "en_US.UTF-8".to_owned()),
                ("PATH".to_owned(), "/a:/b".to_owned()),
                ("A".to_owned(), "b=c".to_owned()),
            ]
        );
    }
}
