use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use anyhow::{Result, ensure};
use fs_err as fs;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

// Pocket ID enforces min=16,printascii on both STATIC_API_KEY and custom client secrets.
const MIN_SECRET_LEN: usize = 16;

/// Validated printable-ASCII secret (`>= 16` bytes) whose `Debug` output is always redacted.
pub struct Secret(String);

impl Secret {
    pub fn parse(raw: &str, label: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(
            trimmed.len() >= MIN_SECRET_LEN,
            "{label} must be at least {MIN_SECRET_LEN} characters"
        );
        ensure!(
            trimmed.bytes().all(|b| (0x20..=0x7E).contains(&b)),
            "{label} must contain only printable ASCII characters"
        );
        Ok(Self(trimmed.to_owned()))
    }

    pub fn from_credential(credentials_dir: impl AsRef<Path>, name: &str) -> Result<Self> {
        let path = credentials_dir.as_ref().join(name);
        let raw = fs::read_to_string(&path)?;
        Self::parse(&raw, &format!("credential '{name}'"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn sha256_hex(&self) -> String {
        hex::encode(Sha256::digest(self.0.as_bytes()))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateChange {
    Unchanged,
    Modified,
}

impl StateChange {
    pub const fn merge(&mut self, other: Self) {
        if matches!(other, Self::Modified) {
            *self = Self::Modified;
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionConfig {
    #[serde(default)]
    pub users: Vec<DesiredUser>,
    #[serde(default)]
    pub groups: Vec<DesiredGroup>,
    #[serde(default)]
    pub clients: Vec<DesiredClient>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesiredUser {
    pub id: String,
    #[serde(flatten)]
    pub profile: UserProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserProfile {
    pub username: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub email: String,
    pub email_verified: bool,
    pub first_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub last_name: String,
    pub display_name: String,
    pub is_admin: bool,
    pub disabled: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserRequest<'a> {
    pub id: &'a str,
    #[serde(flatten)]
    pub profile: &'a UserProfile,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesiredGroup {
    pub name: String,
    pub friendly_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub notes: String,
    #[serde(default)]
    pub member_user_ids: BTreeSet<String>,
}

impl DesiredGroup {
    pub fn meta(&self) -> GroupMeta<'_> {
        GroupMeta {
            name: &self.name,
            friendly_name: &self.friendly_name,
            notes: &self.notes,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMeta<'a> {
    pub name: &'a str,
    pub friendly_name: &'a str,
    pub notes: &'a str,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesiredClient {
    pub id: String,
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub notes: String,
    #[serde(default, rename = "callbackURLs", deserialize_with = "null_as_default")]
    pub callback_urls: Vec<String>,
    #[serde(
        default,
        rename = "logoutCallbackURLs",
        deserialize_with = "null_as_default"
    )]
    pub logout_callback_urls: Vec<String>,
    #[serde(default, rename = "launchURL")]
    pub launch_url: Option<String>,
    pub pkce_enabled: bool,
    pub requires_reauthentication: bool,
    pub skip_consent: bool,
    pub auth: ClientAuth,
    pub access: ClientAccess,
}

impl DesiredClient {
    pub const fn is_public(&self) -> bool {
        matches!(self.auth, ClientAuth::Public)
    }

    pub const fn is_group_restricted(&self) -> bool {
        matches!(self.access, ClientAccess::Restricted { .. })
    }

    pub fn wire_spec(&self) -> ClientSpecRef<'_> {
        ClientSpecRef {
            name: &self.name,
            notes: &self.notes,
            callback_urls: &self.callback_urls,
            logout_callback_urls: &self.logout_callback_urls,
            launch_url: self.launch_url.as_deref(),
            is_public: self.is_public(),
            pkce_enabled: self.pkce_enabled,
            requires_reauthentication: self.requires_reauthentication,
            skip_consent: self.skip_consent,
            is_group_restricted: self.is_group_restricted(),
            disabled: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ClientAuth {
    Public,
    #[serde(rename_all = "camelCase")]
    Confidential {
        secret_credential: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum ClientAccess {
    AllUsers,
    Restricted { groups: BTreeSet<String> },
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors Pocket ID client JSON wire fields"
)]
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSpecRef<'a> {
    pub name: &'a str,
    pub notes: &'a str,
    #[serde(rename = "callbackURLs")]
    pub callback_urls: &'a [String],
    #[serde(rename = "logoutCallbackURLs")]
    pub logout_callback_urls: &'a [String],
    #[serde(rename = "launchURL")]
    pub launch_url: Option<&'a str>,
    pub is_public: bool,
    pub pkce_enabled: bool,
    pub requires_reauthentication: bool,
    pub skip_consent: bool,
    pub is_group_restricted: bool,
    pub disabled: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateClientRequest<'a> {
    pub id: &'a str,
    #[serde(flatten)]
    pub spec: ClientSpecRef<'a>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGroupUsersRequest<'a> {
    pub user_ids: &'a BTreeSet<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAllowedGroupsRequest<'a> {
    pub user_group_ids: &'a BTreeSet<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateSecretRequest<'a> {
    pub secret: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"), rename_all = "camelCase")]
pub struct Page<T> {
    #[serde(default = "Vec::new")]
    pub data: Vec<T>,
    pub pagination: Pagination,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pagination {
    pub total_pages: u64,
}

#[derive(Debug, Deserialize)]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiGroup {
    pub id: String,
    pub friendly_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub notes: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub users: Vec<IdRef>,
}

#[derive(Debug, Deserialize)]
pub struct IdRef {
    pub id: String,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors Pocket ID client JSON wire fields"
)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiClient {
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub notes: String,
    #[serde(default, rename = "callbackURLs", deserialize_with = "null_as_default")]
    pub callback_urls: Vec<String>,
    #[serde(
        default,
        rename = "logoutCallbackURLs",
        deserialize_with = "null_as_default"
    )]
    pub logout_callback_urls: Vec<String>,
    #[serde(default, rename = "launchURL")]
    pub launch_url: Option<String>,
    pub is_public: bool,
    pub pkce_enabled: bool,
    pub requires_reauthentication: bool,
    pub skip_consent: bool,
    pub is_group_restricted: bool,
    pub disabled: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub allowed_user_groups: Vec<IdRef>,
}

impl ApiClient {
    pub fn matches(&self, desired: &ClientSpecRef<'_>) -> bool {
        self.name == desired.name
            && self.notes == desired.notes
            && self.callback_urls.as_slice() == desired.callback_urls
            && self.logout_callback_urls.as_slice() == desired.logout_callback_urls
            && self.launch_url.as_deref() == desired.launch_url
            && self.is_public == desired.is_public
            && self.pkce_enabled == desired.pkce_enabled
            && self.requires_reauthentication == desired.requires_reauthentication
            && self.skip_consent == desired.skip_consent
            && self.is_group_restricted == desired.is_group_restricted
            && self.disabled == desired.disabled
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiClientSecret {
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub created_at: String,
    #[serde(default = "default_true")]
    pub is_active: bool,
}

#[derive(Debug, Deserialize)]
pub struct CreatedSecret {
    pub id: String,
}

fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn secret_validates_length_ascii_and_redacts_debug() {
        assert!(Secret::parse("too-short", "key").is_err());
        assert!(Secret::parse("0123456789abcdef\u{0007}", "key").is_err());
        assert!(Secret::parse("0123456789abcdef\n", "key").is_ok());

        let secret = Secret::parse("  0123456789abcdef  ", "key").expect("valid secret");
        assert_eq!(secret.as_str(), "0123456789abcdef");
        assert_eq!(format!("{secret:?}"), "<redacted>");
        assert_eq!(
            secret.sha256_hex(),
            "9f9f5111f7b27a781f1f1ddde5ebc2dd2b796bfc7365c9c28b548e564176929f"
        );
    }

    #[test]
    fn deserializes_nullable_user_and_tagged_client_variants() {
        let user: UserProfile = serde_json::from_value(json!({
            "username": "sebastian",
            "email": null,
            "emailVerified": true,
            "firstName": "Sebastian",
            "lastName": null,
            "displayName": "Sebastian",
            "isAdmin": true,
            "disabled": false
        }))
        .expect("nullable user");
        assert_eq!(user.email, "");
        assert_eq!(user.last_name, "");

        let cfg: ProvisionConfig = serde_json::from_value(json!({
            "clients": [
                {
                    "id": "pub-app",
                    "name": "Public App",
                    "callbackURLs": ["https://pub.example/cb"],
                    "pkceEnabled": true,
                    "requiresReauthentication": false,
                    "skipConsent": false,
                    "auth": { "kind": "public" },
                    "access": { "mode": "allUsers" }
                },
                {
                    "id": "priv-app",
                    "name": "Private App",
                    "callbackURLs": ["https://priv.example/cb"],
                    "pkceEnabled": false,
                    "requiresReauthentication": true,
                    "skipConsent": true,
                    "auth": { "kind": "confidential", "secretCredential": "clientSecret-priv-app" },
                    "access": { "mode": "restricted", "groups": ["admins", "admins"] }
                }
            ]
        }))
        .expect("valid config");

        assert!(matches!(cfg.clients[0].auth, ClientAuth::Public));
        assert!(matches!(cfg.clients[0].access, ClientAccess::AllUsers));
        assert!(matches!(
            cfg.clients[1].auth,
            ClientAuth::Confidential { ref secret_credential }
                if secret_credential == "clientSecret-priv-app"
        ));
        assert!(matches!(
            cfg.clients[1].access,
            ClientAccess::Restricted { ref groups } if groups.len() == 1 && groups.contains("admins")
        ));
    }
}
