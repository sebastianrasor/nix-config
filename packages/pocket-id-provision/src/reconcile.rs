use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Result, anyhow};
use tracing::info;

use crate::client::PocketId;
use crate::model::{
    ClientAccess, ClientAuth, DesiredClient, DesiredGroup, DesiredUser, ProvisionConfig, Secret,
    StateChange,
};
use crate::state::{ReconcilerState, SecretRecord};

// Pocket ID enforces MaxClientSecrets = 20 (including expired secrets).
pub const MAX_CLIENT_SECRETS: usize = 20;

pub fn reconcile(
    api: &PocketId,
    config: &ProvisionConfig,
    credentials_dir: impl AsRef<Path>,
    state: &mut ReconcilerState,
) -> Result<StateChange> {
    reconcile_users(api, &config.users)?;
    let group_ids = reconcile_groups(api, &config.groups)?;
    reconcile_clients(api, &config.clients, &group_ids, credentials_dir, state)
}

fn reconcile_users(api: &PocketId, users: &[DesiredUser]) -> Result<()> {
    for user in users {
        match api.get_user(&user.id)? {
            None => {
                api.create_user(&user.id, &user.profile)?;
                info!(user.id = %user.id, user.username = %user.profile.username, "user created");
            }
            Some(existing) if existing != user.profile => {
                api.update_user(&user.id, &user.profile)?;
                info!(user.id = %user.id, user.username = %user.profile.username, "user updated");
            }
            Some(_) => {
                info!(user.id = %user.id, user.username = %user.profile.username, "user unchanged");
            }
        }
    }
    Ok(())
}

fn reconcile_groups(api: &PocketId, groups: &[DesiredGroup]) -> Result<BTreeMap<String, String>> {
    let existing_by_name = api.list_groups()?;
    let mut group_ids = BTreeMap::new();

    for group in groups {
        let meta = group.meta();
        let existing = if let Some(gid) = existing_by_name.get(&group.name) {
            let detail = api.get_group(gid)?;
            if detail.friendly_name != meta.friendly_name || detail.notes != meta.notes {
                api.update_group(gid, &meta)?;
                info!(group.name = %group.name, group.id = %gid, "group updated");
            } else {
                info!(group.name = %group.name, group.id = %gid, "group unchanged");
            }
            detail
        } else {
            let created = api.create_group(&meta)?;
            info!(group.name = %group.name, group.id = %created.id, "group created");
            created
        };

        let existing_members: BTreeSet<String> = existing.users.into_iter().map(|u| u.id).collect();
        if existing_members != group.member_user_ids {
            api.set_group_users(&existing.id, &group.member_user_ids)?;
            info!(
                group.name = %group.name,
                member_count = group.member_user_ids.len(),
                "group members updated"
            );
        }

        group_ids.insert(group.name.clone(), existing.id);
    }

    Ok(group_ids)
}

fn reconcile_clients(
    api: &PocketId,
    clients: &[DesiredClient],
    group_ids: &BTreeMap<String, String>,
    credentials_dir: impl AsRef<Path>,
    state: &mut ReconcilerState,
) -> Result<StateChange> {
    let credentials_dir = credentials_dir.as_ref();
    let mut overall = StateChange::Unchanged;

    for client in clients {
        let spec = client.wire_spec();
        let existing = match api.get_client(&client.id)? {
            None => {
                let created = api.create_client(&client.id, &spec)?;
                info!(client.id = %client.id, "client created");
                created
            }
            Some(found) if !found.matches(&spec) => {
                let updated = api.update_client(&client.id, &spec)?;
                info!(client.id = %client.id, "client updated");
                updated
            }
            Some(found) => {
                info!(client.id = %client.id, "client unchanged");
                found
            }
        };

        if let ClientAccess::Restricted { groups } = &client.access {
            let desired_group_ids: BTreeSet<String> = groups
                .iter()
                .map(|name| {
                    group_ids.get(name).cloned().ok_or_else(|| {
                        anyhow!("client '{}' references unknown group '{name}'", client.id)
                    })
                })
                .collect::<Result<_>>()?;
            let existing_group_ids: BTreeSet<String> = existing
                .allowed_user_groups
                .into_iter()
                .map(|g| g.id)
                .collect();
            if existing_group_ids != desired_group_ids {
                api.set_client_allowed_groups(&client.id, &desired_group_ids)?;
                info!(client.id = %client.id, "client allowed groups updated");
            }
        }

        let client_change = match &client.auth {
            ClientAuth::Public => {
                if state.client_secrets.remove(&client.id).is_some() {
                    StateChange::Modified
                } else {
                    StateChange::Unchanged
                }
            }
            ClientAuth::Confidential { secret_credential } => {
                reconcile_client_secret(api, &client.id, secret_credential, credentials_dir, state)?
            }
        };
        overall.merge(client_change);
    }

    Ok(overall)
}

fn reconcile_client_secret(
    api: &PocketId,
    client_id: &str,
    secret_credential: &str,
    credentials_dir: &Path,
    state: &mut ReconcilerState,
) -> Result<StateChange> {
    let secret = Secret::from_credential(credentials_dir, secret_credential)?;
    let desired_sha256 = secret.sha256_hex();
    let mut existing_secrets = api.list_client_secrets(client_id)?;

    if let Some(recorded) = state.client_secrets.get(client_id)
        && recorded.sha256 == desired_sha256
        && let [only] = existing_secrets.as_slice()
        && only.id == recorded.secret_id
        && only.is_active
    {
        info!(client.id = %client_id, "client secret unchanged");
        return Ok(StateChange::Unchanged);
    }

    let to_delete_before = existing_secrets
        .len()
        .saturating_sub(MAX_CLIENT_SECRETS - 1);
    if to_delete_before > 0 {
        existing_secrets.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        for old in existing_secrets.drain(..to_delete_before) {
            api.delete_client_secret(client_id, &old.id)?;
        }
    }

    let new_id = api.create_client_secret(client_id, &secret)?;

    for old in existing_secrets {
        if old.id != new_id {
            api.delete_client_secret(client_id, &old.id)?;
        }
    }

    state.client_secrets.insert(
        client_id.to_owned(),
        SecretRecord {
            secret_id: new_id,
            sha256: desired_sha256,
        },
    );
    info!(client.id = %client_id, "client secret rotated");
    Ok(StateChange::Modified)
}

#[cfg(test)]
mod tests {
    use fs_err as fs;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const USER_ID: &str = "8b3c4d9e-5a12-4f6b-9c01-2d3e4f5a6b7c";
    const INITIAL_SECRET: &str = "initial-client-secret-0123456789";
    const ROTATED_SECRET: &str = "rotated-client-secret-9876543210";

    fn sample_config() -> ProvisionConfig {
        serde_json::from_value(json!({
            "users": [{
                "id": USER_ID,
                "username": "sebastian",
                "email": "print@rasor.us",
                "emailVerified": true,
                "firstName": "Sebastian",
                "lastName": "Rasor",
                "displayName": "Sebastian Rasor",
                "isAdmin": true,
                "disabled": false
            }],
            "groups": [{
                "name": "hydra-admins",
                "friendlyName": "Hydra Admins",
                "notes": "",
                "memberUserIds": [USER_ID]
            }],
            "clients": [{
                "id": "hydra",
                "name": "Hydra",
                "callbackURLs": ["https://hydra.ts.rasor.us/oidc-callback/pocket-id"],
                "pkceEnabled": false,
                "requiresReauthentication": false,
                "skipConsent": false,
                "auth": { "kind": "confidential", "secretCredential": "clientSecret-hydra" },
                "access": { "mode": "restricted", "groups": ["hydra-admins"] }
            }]
        }))
        .expect("valid sample config")
    }

    #[test]
    fn creates_then_is_idempotent_then_updates_and_rotates() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(tmp.path().join("clientSecret-hydra"), INITIAL_SECRET).expect("write secret");
        let api = PocketId::in_memory(1);
        let mut state = ReconcilerState::default();
        let mut config = sample_config();

        // Pass 1: creates user, group + members, client + allowed groups + secret.
        let changed = reconcile(&api, &config, tmp.path(), &mut state).expect("pass 1");
        assert_eq!(changed, StateChange::Modified);
        assert!(api.fake().writes() > 0);
        let first_secret_id = state.client_secrets["hydra"].secret_id.clone();

        // Pass 2: strictly zero writes when nothing changed.
        api.fake().reset_writes();
        let changed = reconcile(&api, &config, tmp.path(), &mut state).expect("pass 2");
        assert_eq!(changed, StateChange::Unchanged);
        assert_eq!(api.fake().writes(), 0);

        // Pass 3: update profile, group notes, callback URLs, and rotate secret.
        api.fake().reset_writes();
        config.users[0].profile.display_name = "Sebastian".to_owned();
        config.groups[0].notes = "CI admins".to_owned();
        config.clients[0]
            .callback_urls
            .push("https://hydra.ts.rasor.us/oidc-callback/alt".to_owned());
        fs::write(tmp.path().join("clientSecret-hydra"), ROTATED_SECRET).expect("rotate secret");

        let changed = reconcile(&api, &config, tmp.path(), &mut state).expect("pass 3");
        assert_eq!(changed, StateChange::Modified);
        assert_ne!(state.client_secrets["hydra"].secret_id, first_secret_id);
        assert_eq!(
            api.fake().secret_hashes("hydra"),
            vec![
                Secret::parse(ROTATED_SECRET, "s")
                    .expect("secret")
                    .sha256_hex()
            ]
        );

        // Pass 4: transition confidential -> public clears stale state entry.
        config.clients[0].auth = ClientAuth::Public;
        let changed = reconcile(&api, &config, tmp.path(), &mut state).expect("pass 4");
        assert_eq!(changed, StateChange::Modified);
        assert!(!state.client_secrets.contains_key("hydra"));
    }

    #[test]
    fn prunes_oldest_secret_at_max_limit_before_creating_replacement() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(tmp.path().join("clientSecret-hydra"), ROTATED_SECRET).expect("write secret");
        let api = PocketId::in_memory(1);
        let config = sample_config();
        let mut state = ReconcilerState::default();

        reconcile(&api, &config, tmp.path(), &mut state).expect("seed initial");
        for idx in 1..MAX_CLIENT_SECRETS {
            api.fake().seed_client_secret(
                "hydra",
                &format!("2026-01-{:02}T00:00:00Z", idx + 1),
                &format!("old-{idx}"),
            );
        }
        state.client_secrets.clear();

        let changed = reconcile(&api, &config, tmp.path(), &mut state).expect("rotate at max");
        assert_eq!(changed, StateChange::Modified);
        assert_eq!(
            api.fake().secret_hashes("hydra"),
            vec![
                Secret::parse(ROTATED_SECRET, "s")
                    .expect("secret")
                    .sha256_hex()
            ]
        );
    }

    #[test]
    fn resolves_preexisting_group_across_pages() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(tmp.path().join("clientSecret-hydra"), INITIAL_SECRET).expect("write secret");
        let api = PocketId::in_memory(1);
        let _ = api.fake().seed_group("alpha", "Alpha");
        let target_id = api.fake().seed_group("hydra-admins", "Hydra Admins");
        let config = sample_config();
        let mut state = ReconcilerState::default();

        reconcile(&api, &config, tmp.path(), &mut state).expect("reconcile");
        assert_eq!(
            api.fake().allowed_groups("hydra"),
            BTreeSet::from([target_id])
        );
    }
}
