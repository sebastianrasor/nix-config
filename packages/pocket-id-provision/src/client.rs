use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;
use ureq::Agent;
use ureq::http::{Response, StatusCode};
use url::Url;

use crate::model::{
    ApiClient, ApiClientSecret, ApiGroup, ClientSpecRef, CreateClientRequest, CreateSecretRequest,
    CreateUserRequest, CreatedSecret, GroupMeta, GroupSummary, Page, Secret,
    UpdateAllowedGroupsRequest, UpdateGroupUsersRequest, UserProfile,
};

const API_KEY_HEADER: &str = "X-API-Key";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const HEALTHZ_RETRY_DELAY: Duration = Duration::from_millis(250);
const GROUP_PAGE_LIMIT: &str = "100";
// Cap HTTP error response bodies so diagnostics remain bounded.
const MAX_ERROR_BODY_BYTES: u64 = 1024;

#[derive(Debug)]
pub struct PocketId(Backend);

#[derive(Debug)]
enum Backend {
    Http(HttpClient),
    #[cfg(test)]
    Memory(memory::FakePocketId),
}

struct HttpClient {
    base_url: Url,
    api_key: Secret,
    agent: Agent,
}

impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field("base_url", &self.base_url.as_str())
            .field("api_key", &self.api_key)
            .finish_non_exhaustive()
    }
}

enum Method<'a, B: Serialize> {
    Get,
    Post(&'a B),
    Patch(&'a B),
    Put(&'a B),
    Delete,
}

impl PocketId {
    pub fn connect(base_url: Url, api_key: Secret) -> Result<Self> {
        ensure!(
            !base_url.cannot_be_a_base(),
            "base URL cannot be a base: {base_url}"
        );
        let agent = Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .new_agent();
        Ok(Self(Backend::Http(HttpClient {
            base_url,
            api_key,
            agent,
        })))
    }

    #[cfg(test)]
    pub fn in_memory(page_size: usize) -> Self {
        Self(Backend::Memory(memory::FakePocketId::new(page_size)))
    }

    #[cfg(test)]
    pub fn fake(&self) -> &memory::FakePocketId {
        match &self.0 {
            Backend::Memory(fake) => fake,
            Backend::Http(_) => unreachable!("expected in-memory backend"),
        }
    }

    pub fn wait_until_ready(&self, timeout: Duration) -> Result<()> {
        match &self.0 {
            Backend::Http(http) => http.wait_until_ready(timeout),
            #[cfg(test)]
            Backend::Memory(_) => Ok(()),
        }
    }

    pub fn get_user(&self, id: &str) -> Result<Option<UserProfile>> {
        match &self.0 {
            Backend::Http(http) => http.get_optional(&["api", "admin", "users", id]),
            #[cfg(test)]
            Backend::Memory(fake) => Ok(fake.get_user(id)),
        }
    }

    pub fn create_user(&self, id: &str, profile: &UserProfile) -> Result<()> {
        match &self.0 {
            Backend::Http(http) => {
                let body = CreateUserRequest { id, profile };
                let _: UserProfile =
                    http.json_request(&["api", "admin", "users"], &[], &Method::Post(&body))?;
            }
            #[cfg(test)]
            Backend::Memory(fake) => {
                fake.create_user(id, profile);
            }
        }
        Ok(())
    }

    pub fn update_user(&self, id: &str, profile: &UserProfile) -> Result<()> {
        match &self.0 {
            Backend::Http(http) => {
                let _: UserProfile = http.json_request(
                    &["api", "admin", "users", id],
                    &[],
                    &Method::Patch(profile),
                )?;
            }
            #[cfg(test)]
            Backend::Memory(fake) => {
                fake.update_user(id, profile);
            }
        }
        Ok(())
    }

    pub fn list_groups(&self) -> Result<BTreeMap<String, String>> {
        let mut by_name = BTreeMap::new();
        let mut page = 1u64;
        loop {
            let resp = self.list_groups_page(page)?;
            for group in resp.data {
                by_name.insert(group.name, group.id);
            }
            if page >= resp.pagination.total_pages {
                break;
            }
            page += 1;
        }
        Ok(by_name)
    }

    fn list_groups_page(&self, page: u64) -> Result<Page<GroupSummary>> {
        match &self.0 {
            Backend::Http(http) => {
                let page_str = page.to_string();
                http.json_request(
                    &["api", "admin", "user-groups"],
                    &[
                        ("pagination[limit]", GROUP_PAGE_LIMIT),
                        ("pagination[page]", &page_str),
                    ],
                    &Method::<()>::Get,
                )
            }
            #[cfg(test)]
            Backend::Memory(fake) => Ok(fake.list_groups_page(page)),
        }
    }

    pub fn get_group(&self, id: &str) -> Result<ApiGroup> {
        match &self.0 {
            Backend::Http(http) => http.json_request(
                &["api", "admin", "user-groups", id],
                &[],
                &Method::<()>::Get,
            ),
            #[cfg(test)]
            Backend::Memory(fake) => fake.get_group(id),
        }
    }

    pub fn create_group(&self, meta: &GroupMeta<'_>) -> Result<ApiGroup> {
        match &self.0 {
            Backend::Http(http) => {
                http.json_request(&["api", "admin", "user-groups"], &[], &Method::Post(meta))
            }
            #[cfg(test)]
            Backend::Memory(fake) => Ok(fake.create_group(meta)),
        }
    }

    pub fn update_group(&self, id: &str, meta: &GroupMeta<'_>) -> Result<()> {
        match &self.0 {
            Backend::Http(http) => {
                let _: ApiGroup = http.json_request(
                    &["api", "admin", "user-groups", id],
                    &[],
                    &Method::Patch(meta),
                )?;
                Ok(())
            }
            #[cfg(test)]
            Backend::Memory(fake) => fake.update_group(id, meta),
        }
    }

    pub fn set_group_users(&self, id: &str, user_ids: &BTreeSet<String>) -> Result<()> {
        match &self.0 {
            Backend::Http(http) => {
                let body = UpdateGroupUsersRequest { user_ids };
                let _: ApiGroup = http.json_request(
                    &["api", "admin", "user-groups", id, "users"],
                    &[],
                    &Method::Put(&body),
                )?;
                Ok(())
            }
            #[cfg(test)]
            Backend::Memory(fake) => fake.set_group_users(id, user_ids),
        }
    }

    pub fn get_client(&self, id: &str) -> Result<Option<ApiClient>> {
        match &self.0 {
            Backend::Http(http) => http.get_optional(&["api", "admin", "clients", id]),
            #[cfg(test)]
            Backend::Memory(fake) => Ok(fake.get_client(id)),
        }
    }

    pub fn create_client(&self, id: &str, spec: &ClientSpecRef<'_>) -> Result<ApiClient> {
        match &self.0 {
            Backend::Http(http) => {
                let body = CreateClientRequest { id, spec: *spec };
                http.json_request(&["api", "admin", "clients"], &[], &Method::Post(&body))
            }
            #[cfg(test)]
            Backend::Memory(fake) => Ok(fake.create_client(id, spec)),
        }
    }

    pub fn update_client(&self, id: &str, spec: &ClientSpecRef<'_>) -> Result<ApiClient> {
        match &self.0 {
            Backend::Http(http) => {
                http.json_request(&["api", "admin", "clients", id], &[], &Method::Patch(spec))
            }
            #[cfg(test)]
            Backend::Memory(fake) => fake.update_client(id, spec),
        }
    }

    pub fn set_client_allowed_groups(&self, id: &str, group_ids: &BTreeSet<String>) -> Result<()> {
        match &self.0 {
            Backend::Http(http) => {
                let body = UpdateAllowedGroupsRequest {
                    user_group_ids: group_ids,
                };
                let _: ApiClient = http.json_request(
                    &["api", "admin", "clients", id, "allowed-user-groups"],
                    &[],
                    &Method::Put(&body),
                )?;
                Ok(())
            }
            #[cfg(test)]
            Backend::Memory(fake) => fake.set_client_allowed_groups(id, group_ids),
        }
    }

    pub fn list_client_secrets(&self, client_id: &str) -> Result<Vec<ApiClientSecret>> {
        match &self.0 {
            Backend::Http(http) => http.json_request(
                &["api", "admin", "clients", client_id, "secrets"],
                &[],
                &Method::<()>::Get,
            ),
            #[cfg(test)]
            Backend::Memory(fake) => fake.list_client_secrets(client_id),
        }
    }

    pub fn create_client_secret(&self, client_id: &str, secret: &Secret) -> Result<String> {
        match &self.0 {
            Backend::Http(http) => {
                let body = CreateSecretRequest {
                    secret: secret.as_str(),
                };
                let created: CreatedSecret = http.json_request(
                    &["api", "admin", "clients", client_id, "secrets"],
                    &[],
                    &Method::Post(&body),
                )?;
                Ok(created.id)
            }
            #[cfg(test)]
            Backend::Memory(fake) => fake.create_client_secret(client_id, secret),
        }
    }

    pub fn delete_client_secret(&self, client_id: &str, secret_id: &str) -> Result<()> {
        match &self.0 {
            Backend::Http(http) => http.empty_request(
                &["api", "admin", "clients", client_id, "secrets", secret_id],
                &Method::<()>::Delete,
            ),
            #[cfg(test)]
            Backend::Memory(fake) => fake.delete_client_secret(client_id, secret_id),
        }
    }
}

impl HttpClient {
    fn wait_until_ready(&self, timeout: Duration) -> Result<()> {
        let url = self.endpoint(&["healthz"], &[]);
        let deadline = Instant::now() + timeout;
        let mut last_error;

        loop {
            match self.agent.get(url.as_str()).call() {
                Ok(resp) if matches!(resp.status(), StatusCode::OK | StatusCode::NO_CONTENT) => {
                    return Ok(());
                }
                Ok(resp) => {
                    last_error = format!("HTTP {}", resp.status().as_u16());
                }
                Err(err) => {
                    last_error = err.to_string();
                }
            }

            let now = Instant::now();
            if now >= deadline {
                break;
            }
            thread::sleep(HEALTHZ_RETRY_DELAY.min(deadline - now));
        }

        bail!(
            "Pocket ID /healthz not ready after {}s (last error: {last_error})",
            timeout.as_secs(),
        );
    }

    fn get_optional<T: DeserializeOwned>(&self, segments: &[&str]) -> Result<Option<T>> {
        let url = self.endpoint(segments, &[]);
        let mut resp = self
            .agent
            .get(url.as_str())
            .header(API_KEY_HEADER, self.api_key.as_str())
            .call()
            .with_context(|| format!("GET {url} failed"))?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!(
                "GET {url} failed with HTTP {}: {}",
                resp.status(),
                read_bounded_body(&mut resp)
            );
        }
        resp.body_mut()
            .read_json::<T>()
            .with_context(|| format!("failed to decode JSON from GET {url}"))
            .map(Some)
    }

    fn json_request<B: Serialize, T: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
        method: &Method<'_, B>,
    ) -> Result<T> {
        let url = self.endpoint(segments, query);
        let (label, mut resp) = self.send(&url, method)?;
        if !resp.status().is_success() {
            bail!(
                "{label} {url} failed with HTTP {}: {}",
                resp.status(),
                read_bounded_body(&mut resp)
            );
        }
        resp.body_mut()
            .read_json::<T>()
            .with_context(|| format!("failed to decode JSON from {label} {url}"))
    }

    fn empty_request<B: Serialize>(&self, segments: &[&str], method: &Method<'_, B>) -> Result<()> {
        let url = self.endpoint(segments, &[]);
        let (label, mut resp) = self.send(&url, method)?;
        if !resp.status().is_success() {
            bail!(
                "{label} {url} failed with HTTP {}: {}",
                resp.status(),
                read_bounded_body(&mut resp)
            );
        }
        Ok(())
    }

    fn send<B: Serialize>(
        &self,
        url: &Url,
        method: &Method<'_, B>,
    ) -> Result<(&'static str, Response<ureq::Body>)> {
        let key = self.api_key.as_str();
        let (label, res) = match method {
            Method::Get => (
                "GET",
                self.agent
                    .get(url.as_str())
                    .header(API_KEY_HEADER, key)
                    .call(),
            ),
            Method::Post(body) => (
                "POST",
                self.agent
                    .post(url.as_str())
                    .header(API_KEY_HEADER, key)
                    .send_json(body),
            ),
            Method::Patch(body) => (
                "PATCH",
                self.agent
                    .patch(url.as_str())
                    .header(API_KEY_HEADER, key)
                    .send_json(body),
            ),
            Method::Put(body) => (
                "PUT",
                self.agent
                    .put(url.as_str())
                    .header(API_KEY_HEADER, key)
                    .send_json(body),
            ),
            Method::Delete => (
                "DELETE",
                self.agent
                    .delete(url.as_str())
                    .header(API_KEY_HEADER, key)
                    .call(),
            ),
        };
        let resp = res.with_context(|| format!("{label} {url} failed"))?;
        Ok((label, resp))
    }

    fn endpoint(&self, segments: &[&str], query: &[(&str, &str)]) -> Url {
        let mut url = self.base_url.clone();
        if let Ok(mut path_segments) = url.path_segments_mut() {
            path_segments.pop_if_empty();
            path_segments.extend(segments);
        }
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for &(key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        url
    }
}

fn read_bounded_body(resp: &mut Response<ureq::Body>) -> String {
    let mut buf = Vec::new();
    if let Err(err) = resp
        .body_mut()
        .as_reader()
        .take(MAX_ERROR_BODY_BYTES + 1)
        .read_to_end(&mut buf)
    {
        return format!("<failed to read body: {err}>");
    }
    let limit = usize::try_from(MAX_ERROR_BODY_BYTES).unwrap_or(1024);
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    let text = String::from_utf8_lossy(&buf);
    if truncated {
        format!("{text}...(truncated)")
    } else {
        text.into_owned()
    }
}

#[cfg(test)]
pub mod memory {
    use std::cell::RefCell;

    use anyhow::{Context, bail};

    use super::*;
    use crate::model::{IdRef, Pagination};
    use crate::reconcile::MAX_CLIENT_SECRETS;

    #[derive(Debug)]
    pub struct FakePocketId {
        store: RefCell<Store>,
        page_size: usize,
    }

    #[derive(Debug, Default)]
    struct Store {
        writes: usize,
        next_group_id: usize,
        next_secret_id: usize,
        users: BTreeMap<String, UserProfile>,
        groups: BTreeMap<String, StoredGroup>,
        clients: BTreeMap<String, StoredClient>,
    }

    #[derive(Debug, Clone)]
    struct StoredGroup {
        id: String,
        name: String,
        friendly_name: String,
        notes: String,
        users: BTreeSet<String>,
    }

    #[expect(
        clippy::struct_excessive_bools,
        reason = "mirrors Pocket ID client JSON wire fields"
    )]
    #[derive(Debug, Clone)]
    struct StoredClient {
        name: String,
        notes: String,
        callback_urls: Vec<String>,
        logout_callback_urls: Vec<String>,
        launch_url: Option<String>,
        is_public: bool,
        pkce_enabled: bool,
        requires_reauthentication: bool,
        skip_consent: bool,
        is_group_restricted: bool,
        disabled: bool,
        allowed_groups: BTreeSet<String>,
        secrets: Vec<StoredSecret>,
    }

    #[derive(Debug, Clone)]
    struct StoredSecret {
        id: String,
        created_at: String,
        is_active: bool,
        sha256: String,
    }

    impl FakePocketId {
        pub fn new(page_size: usize) -> Self {
            Self {
                store: RefCell::new(Store::default()),
                page_size: page_size.max(1),
            }
        }

        pub fn writes(&self) -> usize {
            self.store.borrow().writes
        }

        pub fn reset_writes(&self) {
            self.store.borrow_mut().writes = 0;
        }

        pub fn seed_client_secret(&self, client_id: &str, created_at: &str, sha256: &str) {
            let mut store = self.store.borrow_mut();
            store.next_secret_id += 1;
            let id = format!("sec-{:02}", store.next_secret_id);
            store
                .clients
                .get_mut(client_id)
                .expect("client seeded")
                .secrets
                .push(StoredSecret {
                    id,
                    created_at: created_at.to_owned(),
                    is_active: true,
                    sha256: sha256.to_owned(),
                });
        }

        pub fn seed_group(&self, name: &str, friendly_name: &str) -> String {
            let mut store = self.store.borrow_mut();
            store.next_group_id += 1;
            let id = format!("grp-{}", store.next_group_id);
            store.groups.insert(
                id.clone(),
                StoredGroup {
                    id: id.clone(),
                    name: name.to_owned(),
                    friendly_name: friendly_name.to_owned(),
                    notes: String::new(),
                    users: BTreeSet::new(),
                },
            );
            id
        }

        pub fn secret_hashes(&self, client_id: &str) -> Vec<String> {
            self.store.borrow().clients[client_id]
                .secrets
                .iter()
                .map(|s| s.sha256.clone())
                .collect()
        }

        pub fn allowed_groups(&self, client_id: &str) -> BTreeSet<String> {
            self.store.borrow().clients[client_id]
                .allowed_groups
                .clone()
        }

        pub(super) fn get_user(&self, id: &str) -> Option<UserProfile> {
            self.store.borrow().users.get(id).cloned()
        }

        pub(super) fn create_user(&self, id: &str, profile: &UserProfile) {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            store.users.insert(id.to_owned(), profile.clone());
        }

        pub(super) fn update_user(&self, id: &str, profile: &UserProfile) {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            store.users.insert(id.to_owned(), profile.clone());
        }

        pub(super) fn list_groups_page(&self, page: u64) -> Page<GroupSummary> {
            let store = self.store.borrow();
            let all: Vec<_> = store.groups.values().collect();
            let total_pages = all.len().div_ceil(self.page_size) as u64;
            let page_idx = usize::try_from(page.saturating_sub(1)).unwrap_or(0);
            let data = all
                .chunks(self.page_size)
                .nth(page_idx)
                .unwrap_or(&[])
                .iter()
                .map(|g| GroupSummary {
                    id: g.id.clone(),
                    name: g.name.clone(),
                })
                .collect();
            Page {
                data,
                pagination: Pagination { total_pages },
            }
        }

        pub(super) fn get_group(&self, id: &str) -> Result<ApiGroup> {
            let store = self.store.borrow();
            let g = store.groups.get(id).context("group not found")?;
            Ok(to_api_group(g))
        }

        pub(super) fn create_group(&self, meta: &GroupMeta<'_>) -> ApiGroup {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            store.next_group_id += 1;
            let id = format!("grp-{}", store.next_group_id);
            let group = StoredGroup {
                id: id.clone(),
                name: meta.name.to_owned(),
                friendly_name: meta.friendly_name.to_owned(),
                notes: meta.notes.to_owned(),
                users: BTreeSet::new(),
            };
            let api = to_api_group(&group);
            store.groups.insert(id, group);
            api
        }

        pub(super) fn update_group(&self, id: &str, meta: &GroupMeta<'_>) -> Result<()> {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            let g = store.groups.get_mut(id).context("group not found")?;
            g.friendly_name = meta.friendly_name.to_owned();
            g.notes = meta.notes.to_owned();
            Ok(())
        }

        pub(super) fn set_group_users(&self, id: &str, user_ids: &BTreeSet<String>) -> Result<()> {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            let g = store.groups.get_mut(id).context("group not found")?;
            g.users = user_ids.clone();
            Ok(())
        }

        pub(super) fn get_client(&self, id: &str) -> Option<ApiClient> {
            self.store.borrow().clients.get(id).map(to_api_client)
        }

        pub(super) fn create_client(&self, id: &str, spec: &ClientSpecRef<'_>) -> ApiClient {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            let client = StoredClient {
                name: spec.name.to_owned(),
                notes: spec.notes.to_owned(),
                callback_urls: spec.callback_urls.to_vec(),
                logout_callback_urls: spec.logout_callback_urls.to_vec(),
                launch_url: spec.launch_url.map(str::to_owned),
                is_public: spec.is_public,
                pkce_enabled: spec.pkce_enabled,
                requires_reauthentication: spec.requires_reauthentication,
                skip_consent: spec.skip_consent,
                is_group_restricted: spec.is_group_restricted,
                disabled: spec.disabled,
                allowed_groups: BTreeSet::new(),
                secrets: Vec::new(),
            };
            let api = to_api_client(&client);
            store.clients.insert(id.to_owned(), client);
            api
        }

        pub(super) fn update_client(
            &self,
            id: &str,
            spec: &ClientSpecRef<'_>,
        ) -> Result<ApiClient> {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            let c = store.clients.get_mut(id).context("client not found")?;
            c.name = spec.name.to_owned();
            c.notes = spec.notes.to_owned();
            c.callback_urls = spec.callback_urls.to_vec();
            c.logout_callback_urls = spec.logout_callback_urls.to_vec();
            c.launch_url = spec.launch_url.map(str::to_owned);
            c.is_public = spec.is_public;
            c.pkce_enabled = spec.pkce_enabled;
            c.requires_reauthentication = spec.requires_reauthentication;
            c.skip_consent = spec.skip_consent;
            c.is_group_restricted = spec.is_group_restricted;
            c.disabled = spec.disabled;
            if !spec.is_group_restricted {
                c.allowed_groups.clear();
            }
            Ok(to_api_client(c))
        }

        pub(super) fn set_client_allowed_groups(
            &self,
            id: &str,
            group_ids: &BTreeSet<String>,
        ) -> Result<()> {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            let c = store.clients.get_mut(id).context("client not found")?;
            c.allowed_groups = group_ids.clone();
            Ok(())
        }

        pub(super) fn list_client_secrets(&self, client_id: &str) -> Result<Vec<ApiClientSecret>> {
            let store = self.store.borrow();
            let c = store.clients.get(client_id).context("client not found")?;
            Ok(c.secrets
                .iter()
                .map(|s| ApiClientSecret {
                    id: s.id.clone(),
                    created_at: s.created_at.clone(),
                    is_active: s.is_active,
                })
                .collect())
        }

        pub(super) fn create_client_secret(
            &self,
            client_id: &str,
            secret: &Secret,
        ) -> Result<String> {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            let next_id = store.next_secret_id + 1;
            let c = store
                .clients
                .get_mut(client_id)
                .context("client not found")?;
            if c.is_public {
                bail!("cannot create secret for public client");
            }
            if c.secrets.len() >= MAX_CLIENT_SECRETS {
                bail!("max client secrets ({MAX_CLIENT_SECRETS}) exceeded");
            }
            store.next_secret_id = next_id;
            let id = format!("sec-{next_id:02}");
            store
                .clients
                .get_mut(client_id)
                .context("client not found")?
                .secrets
                .push(StoredSecret {
                    id: id.clone(),
                    created_at: format!("2027-01-{next_id:02}T00:00:00Z"),
                    is_active: true,
                    sha256: secret.sha256_hex(),
                });
            Ok(id)
        }

        pub(super) fn delete_client_secret(&self, client_id: &str, secret_id: &str) -> Result<()> {
            let mut store = self.store.borrow_mut();
            store.writes += 1;
            let c = store
                .clients
                .get_mut(client_id)
                .context("client not found")?;
            c.secrets.retain(|s| s.id != secret_id);
            Ok(())
        }
    }

    fn to_api_group(g: &StoredGroup) -> ApiGroup {
        ApiGroup {
            id: g.id.clone(),
            friendly_name: g.friendly_name.clone(),
            notes: g.notes.clone(),
            users: g.users.iter().cloned().map(|id| IdRef { id }).collect(),
        }
    }

    fn to_api_client(c: &StoredClient) -> ApiClient {
        ApiClient {
            name: c.name.clone(),
            notes: c.notes.clone(),
            callback_urls: c.callback_urls.clone(),
            logout_callback_urls: c.logout_callback_urls.clone(),
            launch_url: c.launch_url.clone(),
            is_public: c.is_public,
            pkce_enabled: c.pkce_enabled,
            requires_reauthentication: c.requires_reauthentication,
            skip_consent: c.skip_consent,
            is_group_restricted: c.is_group_restricted,
            disabled: c.disabled,
            allowed_user_groups: c
                .allowed_groups
                .iter()
                .cloned()
                .map(|id| IdRef { id })
                .collect(),
        }
    }
}
