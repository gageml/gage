//! What a remote's role lets the transfer commands do with it.
//!
//! A backup remote is sent the whole store by `gage backup` and read
//! back by `gage restore`, and no other command uses it. A mirror is
//! fetched whole by `gage fetch` and merged from by named objects, and
//! is never sent to. A remote with no role, and a Git URL or path, is
//! refused nothing here.

use gage_store::{RemoteRole, RemoteStore, Repository};

/// A command that moves objects by name between the store and a
/// repository
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    Push,
    Fetch,
    Merge,
    Pull,
}

/// The role of `repository`, when `transfer` serves a remote of that
/// role. A role it does not serve is an error that names the remote,
/// its role, and the command to use.
pub fn served_role(
    remotes: &RemoteStore<'_>,
    repository: &Repository,
    transfer: Transfer,
) -> anyhow::Result<Option<RemoteRole>> {
    let role = remotes.role(repository)?;
    if let Some(role) = role
        && let Some(refusal) = refusal(repository.name(), role, transfer)
    {
        anyhow::bail!(refusal);
    }
    Ok(role)
}

/// Why `transfer` does not serve remote `name` of `role`, or `None`
/// when it does.
fn refusal(name: &str, role: RemoteRole, transfer: Transfer) -> Option<String> {
    let reason = match (role, transfer) {
        (RemoteRole::Mirror, Transfer::Fetch | Transfer::Merge) => return None,
        (RemoteRole::Backup, Transfer::Push) => {
            return Some(format!(
                "cannot push to {name} because its role is '{role}' - use 'gage backup' instead"
            ));
        }
        (RemoteRole::Backup, Transfer::Fetch) => {
            return Some(format!(
                "cannot fetch from {name} because its role is '{role}' - use 'gage restore' instead"
            ));
        }
        (RemoteRole::Backup, Transfer::Merge) => {
            format!("which is not merged from; take back what it holds with gage restore {name}")
        }
        (RemoteRole::Backup, Transfer::Pull) => {
            format!("which is not pulled from; take back what it holds with gage restore {name}")
        }
        (RemoteRole::Mirror, Transfer::Push) => {
            "which is read only; push to a remote that has no role".to_string()
        }
        (RemoteRole::Mirror, Transfer::Pull) => return Some(mirror_is_fetched_whole(name)),
    };
    Some(format!("{name} is a {role} remote, {reason}"))
}

/// The refusal of a pull of mirror `name`, and of a fetch of it that
/// names objects.
pub fn mirror_is_fetched_whole(name: &str) -> String {
    format!(
        "{name} is a mirror remote, which is fetched whole; fetch it with gage fetch {name} \
         and merge named objects with gage merge {name} <OBJECT>..."
    )
}

#[cfg(test)]
mod tests {
    use gage_store::Store;

    use super::*;

    fn store_with_remotes(dir: &std::path::Path) -> Store {
        let path = dir.join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &dir.join("cache")).unwrap();
        let remotes = RemoteStore::from(&store);
        remotes
            .add("offsite", "/srv/offsite.git", Some(RemoteRole::Backup))
            .unwrap();
        remotes
            .add("site", "/srv/site.git", Some(RemoteRole::Mirror))
            .unwrap();
        remotes.add("up", "/srv/up.git", None).unwrap();
        store
    }

    /// Each command a role does not serve is refused in words that
    /// name the remote, its role, and the command to use.
    #[test]
    fn a_role_refuses_the_commands_it_does_not_serve() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_remotes(tmp.path());
        let remotes = RemoteStore::from(&store);
        let refused = |remote: &str, transfer: Transfer| {
            let repository = remotes.resolve(remote).unwrap();
            served_role(&remotes, &repository, transfer)
                .unwrap_err()
                .to_string()
        };

        assert_eq!(
            refused("offsite", Transfer::Push),
            "cannot push to offsite because its role is 'backup' - use 'gage backup' instead"
        );
        assert_eq!(
            refused("offsite", Transfer::Fetch),
            "cannot fetch from offsite because its role is 'backup' - use 'gage restore' instead"
        );
        assert_eq!(
            refused("offsite", Transfer::Merge),
            "offsite is a backup remote, which is not merged from; \
             take back what it holds with gage restore offsite"
        );
        assert_eq!(
            refused("offsite", Transfer::Pull),
            "offsite is a backup remote, which is not pulled from; \
             take back what it holds with gage restore offsite"
        );
        assert_eq!(
            refused("site", Transfer::Push),
            "site is a mirror remote, which is read only; push to a remote that has no role"
        );
        assert_eq!(
            refused("site", Transfer::Pull),
            "site is a mirror remote, which is fetched whole; fetch it with gage fetch site \
             and merge named objects with gage merge site <OBJECT>..."
        );
    }

    /// A mirror is fetched and merged from, a remote with no role
    /// serves every command, and a URL or path has no role even when
    /// a remote with a role records the same location.
    #[test]
    fn a_mirror_a_remote_with_no_role_and_a_url_are_served() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_remotes(tmp.path());
        let remotes = RemoteStore::from(&store);
        let served = |remote: &str, transfer: Transfer| {
            let repository = remotes.resolve(remote).unwrap();
            served_role(&remotes, &repository, transfer).unwrap()
        };

        for transfer in [Transfer::Fetch, Transfer::Merge] {
            assert_eq!(served("site", transfer), Some(RemoteRole::Mirror));
        }
        for transfer in [
            Transfer::Push,
            Transfer::Fetch,
            Transfer::Merge,
            Transfer::Pull,
        ] {
            assert_eq!(served("up", transfer), None, "{transfer:?}");
            assert_eq!(served("/srv/offsite.git", transfer), None, "{transfer:?}");
        }
    }
}
