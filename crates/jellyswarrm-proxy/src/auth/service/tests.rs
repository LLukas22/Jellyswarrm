//! Local accounts, saved backend credentials (also those of old installations),
//! and the sessions that depend on them.
use super::*;
use crate::{
    auth::credentials::password_work,
    test_support::{memory_pool, MediaFixture},
};

struct Fixture {
    media: MediaFixture,
    user: LocalUser,
    server: Server,
}

impl std::ops::Deref for Fixture {
    type Target = UserAuthorizationService;
    fn deref(&self) -> &UserAuthorizationService {
        &self.media.user_authorization
    }
}

/// A user with the password `before`, and a server.
async fn setup() -> Fixture {
    let media = MediaFixture::in_memory().await;
    let server = media
        .add_server("Backend", "http://localhost:8096", 100)
        .await;
    let users = &media.user_authorization;
    let user = users.fixture_user("local", &"before".into()).await.unwrap();
    Fixture {
        media,
        user,
        server,
    }
}

impl Fixture {
    async fn map(&self, server: &Server, username: &str, password: &str) -> i64 {
        self.add_server_mapping(&self.user.id, server, username, &password.into())
            .await
            .unwrap()
    }

    async fn mapping(&self) -> ServerMapping {
        self.get_server_mapping(&self.user.id, self.server.id)
            .await
            .unwrap()
            .unwrap()
    }

    /// The mapping's credential as the backend gets it now.
    async fn secret(&self) -> String {
        let user = self.get_user_by_id(&self.user.id).await.unwrap().unwrap();
        let saved = self.decrypt_mapping(&user, &self.mapping().await, None);
        saved.unwrap().secret.into_inner()
    }

    async fn sign_in(&self, server: &Server) {
        let client = Authorization {
            client: "Jellyfin Web".into(),
            device: "Firefox".into(),
            device_id: "device".into(),
            version: "10.0.0".into(),
            token: None,
        };
        let (token, account) = ("token".into(), "remote-id".into());
        self.bind_fixture_login(&self.user.id, server, &client, token, account, None)
            .await
            .unwrap();
    }

    async fn sessions(&self) -> Vec<(AuthorizationSession, Server)> {
        self.media
            .user_authorization
            .sessions(&self.user.id, None)
            .await
            .unwrap()
    }

    /// Store the user's password like an old installation.
    async fn use_sha256_password(&self) {
        let _changed = AuthChange;
        sqlx::query("UPDATE users SET original_password_hash = ?, local_credential_kind = 'password' WHERE id = ?")
            .bind(HashedPassword::from_password("before"))
            .bind(&self.user.id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn change_password(&self, old: &str, new: &str) -> bool {
        self.update_user_password(&self.user.id, &old.into(), &new.into())
            .await
            .unwrap()
    }
}

fn encrypted(password_or_hash: &str, value: &str) -> String {
    let key = EncryptionKey::from_password(password_or_hash);
    key.encrypt(&value.into()).unwrap().as_str().to_owned()
}

fn hash(password: &str) -> String {
    HashedPassword::from_password(password).as_str().to_owned()
}

const AMBIGUOUS: &str = "ABCDEFGHIJKLMNOPQRSTabcdefghijklmnopqrst";

#[tokio::test]
async fn user_lookups_accept_equivalent_uuid_formats() {
    let f = setup().await;
    f.map(&f.server, "remote", "secret").await;
    f.sign_in(&f.server).await;
    let users = &f.media.user_authorization;
    let uuid = uuid::Uuid::parse_str(&f.user.id).unwrap();
    for id in [
        uuid.simple().to_string(),
        uuid.hyphenated().to_string(),
        uuid.simple().to_string().to_uppercase(),
        uuid.hyphenated().to_string().to_uppercase(),
    ] {
        let user = f.get_user_by_id(&id).await.unwrap().unwrap();
        assert_eq!(user.id, f.user.id);
        assert_eq!(users.sessions(&id, None).await.unwrap().len(), 1);
    }
    for unknown in ["unknown", &uuid::Uuid::new_v4().hyphenated().to_string()] {
        assert!(f.get_user_by_id(unknown).await.unwrap().is_none());
        assert!(users.sessions(unknown, None).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn delayed_password_change_cannot_overwrite_newer_credentials_or_mappings() {
    let f = setup().await;
    let id = f.map(&f.server, "remote", "backend-secret").await;
    f.make_legacy(id, &encrypted(&hash("before"), "backend-secret"))
        .await;

    // Both requests verified the same old credential. The second one commits
    // while the first still hashes its new password.
    let delayed = LocalCredential::from_password(&"delayed".into()).await;
    assert!(f.change_password("before", "newer").await);
    let winner = f.get_user_by_id(&f.user.id).await.unwrap().unwrap();
    let saved = f.mapping().await;
    assert_eq!(saved.credential_format, CredentialFormat::SessionV1);
    assert!(!f
        .replace_credential(&f.user, &"before".into(), &delayed.unwrap())
        .await
        .unwrap());

    let current = f.get_user_by_id(&f.user.id).await.unwrap().unwrap();
    assert_eq!(current.local_credential, winner.local_credential);
    assert_eq!(f.mapping().await.auth, saved.auth);
    assert_eq!(f.secret().await, "backend-secret");

    // Also reject a request whose earlier UI verification became stale
    // during backend validation, before entering the service at all.
    assert!(!f.change_password("before", "stale").await);
    for (password, valid) in [("newer", true), ("delayed", false), ("stale", false)] {
        let verified = f.verify_user_password(&f.user.id, &password.into()).await;
        assert_eq!(verified.unwrap(), valid);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn password_work_runs_off_runtime_and_verifiers_use_distinct_salts() {
    let runtime_thread = std::thread::current().id();
    let worker_thread = password_work(|| std::thread::current().id()).await.unwrap();
    assert_ne!(runtime_thread, worker_thread);
    let password = "password".into();
    let first = LocalCredential::from_password(&password).await.unwrap();
    let second = LocalCredential::from_password(&password).await.unwrap();
    assert_ne!(first, second);
    assert!(first.verify_async(&password).await.unwrap());
    assert!(!first.verify_async(&"wrong".into()).await.unwrap());
}

/// Every way old installations stored a backend password. It is upgraded as
/// soon as it can be read, and only then may the old password hash go.
#[tokio::test]
async fn old_backend_passwords_upgrade_once_they_can_be_read() {
    for (stored, readable_before_login) in [
        ("backend-password".to_owned(), true),
        (encrypted(&hash("before"), "backend-password"), true),
        (encrypted(&hash("admin"), "backend-password"), true),
        (encrypted("admin", "backend-password"), true),
        // Keyed by the password itself, not by its stored hash.
        (encrypted("before", "backend-password"), false),
    ] {
        let f = setup().await;
        f.use_sha256_password().await;
        let id = f.map(&f.server, "remote", "").await;
        f.sign_in(&f.server).await;
        f.make_legacy(id, &stored).await;
        f.migrate_admin_mappings(&crate::auth::credentials::legacy_admin_keys(
            &"admin".into(),
        ))
        .await
        .unwrap();
        let sign_in = async |password: &str| {
            f.get_user_by_credentials("local", &password.into())
                .await
                .unwrap()
        };

        assert!(sign_in("wrong").await.is_none());
        let upgraded = f.mapping().await.credential_format == CredentialFormat::SessionV1;
        assert_eq!(upgraded, readable_before_login, "{stored}");
        let user = sign_in("before").await.unwrap();
        assert!(matches!(user.local_credential, LocalCredential::Argon2(_)));
        let mapping = f.mapping().await;
        assert_eq!(mapping.id, id);
        assert_eq!(mapping.credential_format, CredentialFormat::SessionV1);
        assert_eq!(f.secret().await, "backend-password");
        assert_eq!(f.sessions().await.len(), 1);
        assert!(sign_in("before").await.is_some());

        // Another secret cannot read what this one encrypted.
        let other = UserAuthorizationService::with_secret(f.pool.clone(), &[9; 64]);
        assert!(other
            .unwrap()
            .decrypt_mapping(&user, &mapping, None)
            .is_err());
    }
}

#[tokio::test]
async fn ambiguous_base64_legacy_plaintext_is_not_reencrypted_on_read() {
    let f = setup().await;
    f.use_sha256_password().await;
    let id = f.map(&f.server, "remote", "").await;
    f.make_legacy(id, AMBIGUOUS).await;
    assert_eq!(
        f.mapping().await.credential_format,
        CredentialFormat::Legacy
    );
    assert_eq!(f.secret().await, AMBIGUOUS);
    // Nor does it let the hash go that may be its key.
    let user = f.get_user_by_credentials("local", &"before".into()).await;
    let user = user.unwrap().unwrap();
    assert!(matches!(
        user.local_credential,
        LocalCredential::Password(_)
    ));
    // Losing its key would lose the password as well.
    assert!(f
        .update_user_password(&f.user.id, &"before".into(), &"after".into())
        .await
        .is_err());
    assert!(f
        .verify_user_password(&f.user.id, &"before".into())
        .await
        .unwrap());
}

#[tokio::test]
async fn quick_connect_tokens_survive_password_changes_and_can_become_passwords() {
    let hashes = [hash("before"), hash("admin")];
    for stored in hashes.iter().map(Some).chain([None]) {
        let f = setup().await;
        f.use_sha256_password().await;
        let id = f
            .add_quick_connect_mapping(&f.user.id, &f.server, "Remote", "remote-id", "token")
            .await
            .unwrap();
        if let Some(hash) = stored {
            f.make_legacy(id, &encrypted(hash, "token")).await;
            f.migrate_admin_mappings(&crate::auth::credentials::legacy_admin_keys(
                &"admin".into(),
            ))
            .await
            .unwrap();
        }
        assert!(f.change_password("before", "after").await);
        let mapping = f.mapping().await;
        assert_eq!(mapping.credential_format, CredentialFormat::SessionV1);
        assert!(
            matches!(&mapping.auth, MappingAuth::QuickConnect { backend_user_id, .. }
            if backend_user_id == "remote-id")
        );
        assert_eq!(f.secret().await, "token");

        assert_eq!(f.map(&f.server, "Remote", "password").await, id);
        assert!(matches!(
            f.mapping().await.auth,
            MappingAuth::Password { .. }
        ));
        assert_eq!(f.secret().await, "password");
        let token: Option<String> =
            sqlx::query_scalar("SELECT encrypted_token FROM server_mappings WHERE id = ?")
                .bind(id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert!(token.is_none());
    }
}

#[tokio::test]
async fn api_keys_belong_to_their_owner_and_end_with_the_account() {
    let f = setup().await;
    let other = f.fixture_user("other", &"password".into()).await.unwrap();
    let (first, _) = f.create_api_key(&f.user, "Seerr").await.unwrap();
    let (second, _) = f.create_api_key(&f.user, "Seerr").await.unwrap();
    f.create_api_key(&other, "Other").await.unwrap();

    let (owner, credential) = f
        .resolve_credential(&first.access_token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner.id, f.user.id);
    assert!(matches!(credential, CallerCredential::ApplicationKey(_)));
    let listed = f.list_api_keys(&f.user.id).await.unwrap();
    let listed: Vec<_> = listed.into_iter().map(|key| key.access_token).collect();
    assert_eq!(listed, [first.access_token.clone(), second.access_token]);

    f.delete_user(&f.user.id).await.unwrap();
    let resolved = f.resolve_credential(&first.access_token).await;
    assert!(resolved.unwrap().is_none());
}

#[test]
fn devices_are_read_from_user_agents() {
    for (agent, client, version, device) in [
        ("Switchfin/0.7.4 (Linux)", "Switchfin", "0.7.4", "Linux"),
        ("Jellyfin Web/10.8.13", "Jellyfin Web", "10.8.13", "Unknown"),
        (
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            "Mozilla",
            "5.0",
            "Windows",
        ),
        (
            "Jellyfin Mobile/1.0.0 (iOS)",
            "Jellyfin Mobile",
            "1.0.0",
            "iOS",
        ),
        (
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15",
            "Mozilla",
            "5.0",
            "macOS",
        ),
        (
            "Mozilla/5.0 (Linux; Android 11; SM-G991B) AppleWebKit/537.36",
            "Mozilla",
            "5.0",
            "Android",
        ),
        ("SomeUnknownClient", "SomeUnknownClient", "0.0.0", "Unknown"),
    ] {
        let parsed = Device::from_useragent(agent);
        assert_eq!(parsed.client, client);
        assert_eq!(parsed.version, version);
        assert_eq!(parsed.device, device);
    }
}

#[tokio::test]
async fn existing_users_keep_their_password_and_identity() {
    let service = UserAuthorizationService::new(memory_pool().await);
    let (right, wrong): (Password, Password) = ("password-1".into(), "password-2".into());
    let first = service.get_or_create_user("testuser", &right).await;
    let first = first.unwrap();
    let second = service.get_or_create_user(" TestUser ", &wrong).await;
    let second = second.unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(first.local_credential, second.local_credential);
    assert_eq!(service.list_users().await.unwrap().len(), 1);

    let resolve = |password| service.resolve_or_create_login_user("TESTUSER", password);
    assert!(resolve(&wrong).await.unwrap().is_none());
    assert_eq!(resolve(&right).await.unwrap().unwrap().id, first.id);
}

#[tokio::test]
async fn login_screen_visibility_defaults_to_hidden_and_can_be_toggled() {
    let service = UserAuthorizationService::new(memory_pool().await);
    let shown = service.create_user("Shown", &"".into()).await.unwrap();
    let hidden = service.create_user("hidden", &"".into()).await.unwrap();
    let show = |id, shown| service.set_shown_on_login_screen(id, shown);

    assert!(!service.is_shown_on_login_screen(&shown.id).await.unwrap());
    assert!(service.list_login_screen_users().await.unwrap().is_empty());
    assert!(show(&shown.id, true).await.unwrap());
    assert!(service.is_shown_on_login_screen(&shown.id).await.unwrap());
    assert!(!service.is_shown_on_login_screen(&hidden.id).await.unwrap());
    let listed = service.list_login_screen_users().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, shown.id);

    assert!(show(&shown.id, false).await.unwrap());
    assert!(service.list_login_screen_users().await.unwrap().is_empty());
    assert!(!show("missing", true).await.unwrap());
}

#[tokio::test]
async fn unsafe_login_tile_names_remain_manual_only() {
    let service = UserAuthorizationService::new(memory_pool().await);
    for name in [
        "Family <TV>",
        "Room &amp; Board",
        "A \"nickname\"",
        "Line\nbreak",
    ] {
        let user = service.create_user(name, &"".into()).await.unwrap();
        assert!(matches!(
            service.set_shown_on_login_screen(&user.id, true).await,
            Err(LoginScreenError::UnsafeName)
        ));
        assert!(!service.is_shown_on_login_screen(&user.id).await.unwrap());
        // A visibility flag persisted by an earlier release must also be safe to read.
        sqlx::query("UPDATE users SET show_on_login_screen = TRUE WHERE id = ?")
            .bind(&user.id)
            .execute(&service.pool)
            .await
            .unwrap();
        let user = service.get_user_by_credentials(name, &"".into()).await;
        assert!(user.unwrap().is_some());
    }
    assert!(service.list_login_screen_users().await.unwrap().is_empty());
}

#[tokio::test]
async fn passwords_may_be_empty_and_change_without_touching_mappings() {
    let f = setup().await;
    f.map(&f.server, "remote", "").await;
    assert_eq!(f.secret().await, "");
    f.map(&f.server, "remote", "mapped-secret").await;
    for (old, new) in [("before", ""), ("", "again")] {
        assert!(f.change_password(old, new).await);
        let user = f.get_user_by_id(&f.user.id).await.unwrap().unwrap();
        let passwordless = user.local_credential == LocalCredential::Passwordless;
        assert_eq!(passwordless, new.is_empty());
        assert!(user.local_credential.verify(&new.into()));
        assert!(!user.local_credential.verify(&old.into()));
        assert_eq!(f.secret().await, "mapped-secret");
    }
}

#[tokio::test]
async fn servers_and_sessions_are_listed_by_priority_until_they_end() {
    let f = setup().await;
    let high = f.media.add_server("High", "http://high:8096/", 200).await;
    for server in [&f.server, &high] {
        f.map(server, "remote", "secret").await;
        f.sign_in(server).await;
    }
    let servers = f.get_mapped_servers(&f.user.id).await.unwrap();
    let names: Vec<_> = servers.iter().map(|server| server.name.as_str()).collect();
    assert_eq!(names, ["High", "Backend"]);
    assert_eq!(servers[0].url.as_str(), "http://high:8096");

    let sessions = f.sessions().await;
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].1.name, "High");
    assert_eq!(sessions[0].1.priority, 200);
    assert_eq!(sessions[1].0.device.client, "Jellyfin Web");
    assert_eq!(sessions[1].0.jellyfin_token, "token");

    let id = f.mapping().await.id;
    assert!(f.delete_server_mapping(id).await.unwrap());
    assert!(!f.delete_server_mapping(id).await.unwrap());
    assert_eq!(f.sessions().await.len(), 1);
    let ended = f.delete_all_sessions_for_user(&f.user.id).await.unwrap();
    assert_eq!(ended, 1);
    let login = f.resolve_credential(&f.user.fixture_token).await;
    assert!(login.unwrap().is_none());
}

#[tokio::test]
async fn only_changed_credentials_end_the_sessions_of_a_mapping() {
    for (username, password, kept) in [
        ("remote", "secret", 1),
        (" Remote ", "secret", 1),
        ("other", "secret", 0),
        ("remote", "other", 0),
    ] {
        let f = setup().await;
        let id = f.map(&f.server, "remote", "secret").await;
        f.sign_in(&f.server).await;
        assert_eq!(f.map(&f.server, username, password).await, id);
        assert_eq!(f.sessions().await.len(), kept, "{username} {password}");
    }
}

#[tokio::test]
async fn admin_update_user_account_renames_and_resets_password_preserving_session_v1_mappings() {
    let f = setup().await;
    let dave = f.create_user("dave", &"old-local-pw".into()).await.unwrap();
    let _other = f.create_user("alice", &"other-pw".into()).await.unwrap();
    f.add_server_mapping(&dave.id, &f.server, "dave_backend", &"backend-pw".into())
        .await
        .unwrap();

    let err = f
        .admin_update_user_account(&dave.id, Some("Alice"), None)
        .await
        .unwrap_err();
    assert!(matches!(err, AdminUpdateUserError::UsernameTaken));

    let changed = f
        .admin_update_user_account(&dave.id, Some("David"), Some(&"new-local-pw".into()))
        .await
        .unwrap();
    assert!(changed);

    assert!(f
        .get_user_by_credentials("David", &"new-local-pw".into())
        .await
        .unwrap()
        .is_some());
    assert!(f
        .get_user_by_credentials("David", &"old-local-pw".into())
        .await
        .unwrap()
        .is_none());

    let mappings = f.list_server_mappings(&dave.id).await.unwrap();
    assert_eq!(mappings.len(), 1);
    assert_eq!(mappings[0].auth.username(), "dave_backend");
    assert_eq!(mappings[0].credential_format, CredentialFormat::SessionV1);
}

#[tokio::test]
async fn merge_local_users_combines_distinct_usernames_across_three_servers() {
    let f = setup().await;
    let s2 = f.media.add_server("S2", "http://s2.local:8096", 90).await;
    let s3 = f.media.add_server("S3", "http://s3.local:8096", 80).await;

    let target = f.create_user("David", &"pw1".into()).await.unwrap();
    let source = f.create_user("Dav", &"pw2".into()).await.unwrap();

    f.add_server_mapping(&target.id, &f.server, "dave", &"p1".into())
        .await
        .unwrap();
    f.add_server_mapping(&source.id, &f.server, "dup", &"px".into())
        .await
        .unwrap();
    f.add_server_mapping(&source.id, &s2, "Dav", &"p2".into())
        .await
        .unwrap();
    f.add_server_mapping(&source.id, &s3, "david3", &"p3".into())
        .await
        .unwrap();

    // Source user has a library limit on S2; it must move with the mapping.
    sqlx::query(
        "INSERT INTO user_library_limits (user_id, server_id, library_ids) VALUES (?, ?, ?)",
    )
    .bind(&source.id)
    .bind(s2.id.as_i64())
    .bind(r#"["anime-s2"]"#)
    .execute(&f.pool)
    .await
    .unwrap();

    let report = f
        .merge_local_users(&target.id, &source.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.moved_mappings, 2);
    assert_eq!(report.skipped_conflicts, 1);

    assert!(f.get_user_by_id(&source.id).await.unwrap().is_none());
    let mappings = f.list_server_mappings(&target.id).await.unwrap();
    assert_eq!(mappings.len(), 3);
    assert!(mappings
        .iter()
        .any(|m| m.server_id == f.server.id && m.auth.username() == "dave"));
    assert!(mappings
        .iter()
        .any(|m| m.server_id == s2.id && m.auth.username() == "Dav"));
    assert!(mappings
        .iter()
        .any(|m| m.server_id == s3.id && m.auth.username() == "david3"));

    let moved_libs: String = sqlx::query_scalar(
        "SELECT library_ids FROM user_library_limits WHERE user_id = ? AND server_id = ?",
    )
    .bind(&target.id)
    .bind(s2.id.as_i64())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(moved_libs, r#"["anime-s2"]"#);
}
