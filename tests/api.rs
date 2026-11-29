//! The relay's behavior as its users and admin see it, over HTTP.

mod common;

use axum::http::StatusCode;
use common::{Relay, bearer};
use serde_json::{Value, json};

// ── Pages and what each listener serves ──

#[tokio::test]
async fn listeners_serve_their_own_surfaces() {
    let r = Relay::start().await;
    assert_eq!(r.lan("GET", "/healthz", &[], None).await.status, StatusCode::OK);
    assert_eq!(r.lan("GET", "/", &[], None).await.status, StatusCode::OK);
    assert_eq!(r.lan("GET", "/admin", &[], None).await.status, StatusCode::OK);
    assert_eq!(r.public("GET", "/", &[], None).await.status, StatusCode::OK);
    // LazyCat sign-in trusts gateway headers anyone could forge on the public side
    let forged = [("x-hc-user-id", "yao"), ("x-hc-user-role", "ADMIN")];
    assert_eq!(r.public("GET", "/auth/sso", &forged, None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(r.public("GET", "/admin", &[], None).await.status, StatusCode::NOT_FOUND);
    let auth = bearer(&r.admin);
    assert_eq!(r.public("GET", "/admin/users", &[("authorization", &auth)], None).await.status, StatusCode::NOT_FOUND);
    // Behind the gateway its headers alone make an admin (a plain download link); not a LazyCat user's
    assert_eq!(r.lan("GET", "/admin/users", &forged, None).await.status, StatusCode::OK);
    assert_eq!(r.lan("GET", "/admin/users", &[("x-hc-user-id", "someone")], None).await.status, StatusCode::UNAUTHORIZED);

    let lan = r.lan("GET", "/auth/options", &[], None).await.json();
    assert_eq!(lan, json!({ "public": false, "register": false }));
    let public = r.public("GET", "/auth/options", &[], None).await.json();
    assert_eq!(public, json!({ "public": true, "register": false }));
}

#[tokio::test]
async fn pages_reference_their_scripts_by_content_hash() {
    let r = Relay::start().await;
    for (side_page, admin) in [("/", false), ("/admin", true)] {
        let page = if admin { r.lan("GET", side_page, &[], None).await } else { r.public("GET", side_page, &[], None).await };
        let start = page.text.find("/static/usage-chart.js?v=").unwrap_or_else(|| panic!("{side_page} has no hashed script URL"));
        let url: String = page.text[start..].chars().take_while(|c| *c != '"').collect();
        let js = r.lan("GET", &url, &[], None).await;
        assert_eq!(js.status, StatusCode::OK);
        assert!(js.headers["content-type"].to_str().unwrap().contains("javascript"));
        assert!(js.text.contains("UsageView"));
    }
}

// ── Signing in ──

#[tokio::test]
async fn lazycat_sign_in() {
    let r = Relay::start().await;
    assert_eq!(r.lan("GET", "/auth/sso", &[], None).await.status, StatusCode::UNAUTHORIZED);
    // A LazyCat user the admin hasn't added
    assert_eq!(r.lan("GET", "/auth/sso", &[("x-hc-user-id", "stranger")], None).await.status, StatusCode::FORBIDDEN);
    r.user("added", "password-1").await;
    let sso = r.lan("GET", "/auth/sso", &[("x-hc-user-id", "added")], None).await;
    assert_eq!(sso.status, StatusCode::OK);
    assert!(sso.json()["api_key"].as_str().unwrap().starts_with("sk-added-relay-"));
}

#[tokio::test]
async fn passwords_sign_in_on_the_public_side_only() {
    let r = Relay::start().await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let creds = json!({ "username": "bob", "password": "bobpassword1" });
    assert_eq!(r.lan("POST", "/auth/login", &[], Some(creds.clone())).await.status, StatusCode::FORBIDDEN);
    let ok = r.public("POST", "/auth/login", &[], Some(creds)).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(ok.json()["api_key"], key.as_str());
    let wrong = r.public("POST", "/auth/login", &[], Some(json!({ "username": "bob", "password": "nope" }))).await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    let nobody = r.public("POST", "/auth/login", &[], Some(json!({ "username": "nobody", "password": "nope" }))).await;
    assert_eq!(nobody.status, StatusCode::UNAUTHORIZED);
    // Registration only bootstraps a non-LazyCat install
    let reg = r.public("POST", "/auth/register", &[], Some(json!({ "username": "x", "password": "y", "email": "x@y" }))).await;
    assert_eq!(reg.status, StatusCode::NOT_FOUND);
    assert_eq!(r.lan("POST", "/auth/register", &[], Some(json!({ "username": "x", "password": "y", "email": "x@y" }))).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn repeated_failures_shut_an_address_out() {
    let r = Relay::start().await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let attacker = [("cf-connecting-ip", "203.0.113.9")];
    for _ in 0..10 {
        let w = r.public("POST", "/auth/login", &attacker, Some(json!({ "username": "bob", "password": "guess" }))).await;
        assert_eq!(w.status, StatusCode::UNAUTHORIZED);
    }
    let right = r.public("POST", "/auth/login", &attacker, Some(json!({ "username": "bob", "password": "bobpassword1" }))).await;
    assert_eq!(right.status, StatusCode::TOO_MANY_REQUESTS);
    let auth = bearer(&key);
    assert_eq!(r.public("GET", "/v1/models", &[attacker[0], ("authorization", &auth)], None).await.status, StatusCode::TOO_MANY_REQUESTS);
    // Others are unaffected
    assert_eq!(r.public("GET", "/v1/models", &[("authorization", &auth)], None).await.status, StatusCode::OK);
    // Bad API keys count too
    let other = [("cf-connecting-ip", "203.0.113.10"), ("authorization", "Bearer sk-nope")];
    for _ in 0..10 {
        assert_eq!(r.public("GET", "/v1/models", &other, None).await.status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(r.public("GET", "/v1/models", &other, None).await.status, StatusCode::TOO_MANY_REQUESTS);
}

// ── Admin ──

#[tokio::test]
async fn admin_api_takes_only_an_admin_session() {
    let r = Relay::start().await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let session = r.login("bob", "bobpassword1").await;
    assert_eq!(r.lan("GET", "/admin/users", &[], None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.lan("GET", "/admin/users", &[("authorization", &bearer(&key))], None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.lan("GET", "/admin/users", &[("authorization", &bearer(&session))], None).await.status, StatusCode::FORBIDDEN);
    let users = r.admin("GET", "/admin/users", None).await;
    assert_eq!(users.status, StatusCode::OK);
    let names: Vec<_> = users.json().as_array().unwrap().iter().map(|u| u["username"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["yao", "bob"]);
    assert!(!users.text.contains("password"), "password hashes never leave the server");
}

#[tokio::test]
async fn admin_manages_users() {
    let r = Relay::start().await;
    let (id, key) = r.user("bob", "bobpassword1").await;
    assert_eq!(r.admin("POST", "/admin/users", Some(json!({ "username": "bob" }))).await.status, StatusCode::CONFLICT);
    assert_eq!(r.admin("PUT", &format!("/admin/users/{id}/password"), Some(json!({ "password": "short" }))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.admin("PUT", "/admin/users/999/password", Some(json!({ "password": "long-enough" }))).await.status, StatusCode::NOT_FOUND);
    let (other, _) = r.user("carol", "carolpassword").await;
    for user in [id, other] {
        r.admin("POST", "/admin/limits", Some(json!({ "user_id": user, "max_requests": 5 }))).await;
    }
    assert_eq!(r.admin("DELETE", &format!("/admin/users/{id}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(r.lan("GET", "/v1/models", &[("authorization", &bearer(&key))], None).await.status, StatusCode::UNAUTHORIZED);
    // Their limits go with them; others' stay
    let left: Vec<_> = r.admin("GET", "/admin/limits", None).await.json().as_array().unwrap().iter().map(|l| l["user_id"].as_i64().unwrap()).collect();
    assert_eq!(left, [other]);
}

#[tokio::test]
async fn admin_sees_provider_keys_by_their_tail_only() {
    let r = Relay::start().await;
    let id = r.provider("fake", &["secret-key-abcd"]).await;
    let keys = r.admin("GET", &format!("/admin/keys/{id}"), None).await;
    assert_eq!(keys.status, StatusCode::OK);
    assert!(!keys.text.contains("secret-key"));
    assert_eq!(keys.json()[0]["api_key"], "…abcd");
    let providers = r.admin("GET", "/admin/providers", None).await.json();
    assert_eq!(providers[0]["name"], "fake");
    assert!(providers[0].get("api_key").is_none());
    assert_eq!(r.admin("GET", "/admin/catalog", None).await.json(), json!(["fake/m1", "fake/m2"]));
}

#[tokio::test]
async fn public_url_is_validated() {
    let r = Relay::start().await;
    for bad in ["ftp://x.y", "https://x.y/path", "not a url"] {
        assert_eq!(r.admin("PUT", "/admin/public-url", Some(json!({ "url": bad }))).await.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    assert_eq!(r.admin("PUT", "/admin/public-url", Some(json!({ "url": "https://relay.example.com/" }))).await.status, StatusCode::NO_CONTENT);
    let (_, key) = r.user("bob", "bobpassword1").await;
    let cfg = r.public("GET", "/v1/user/config", &[("authorization", &bearer(&key))], None).await.json();
    assert_eq!(cfg, json!({ "public_url": "https://relay.example.com", "backup_url": null }));
}

#[tokio::test]
async fn tunnel_is_unavailable_without_cloudflared() {
    let r = Relay::start().await;
    let st = r.admin("GET", "/admin/tunnel", None).await.json();
    assert_eq!((st["available"].clone(), st["state"].clone()), (json!(false), json!("off")));
    assert_eq!(r.admin("PUT", "/admin/tunnel", Some(json!({ "token": "x" }))).await.status, StatusCode::NOT_IMPLEMENTED);
}

// ── What a user can do, on the page (session) and over the API (key) ──

#[tokio::test]
async fn user_features_work_by_session_and_by_key() {
    let r = Relay::start().await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let session = r.login("bob", "bobpassword1").await;
    for (prefix, token) in [("/user", session.clone()), ("/v1/user", key.clone())] {
        let auth = bearer(&token);
        let h = [("authorization", auth.as_str())];
        assert_eq!(r.public("GET", &format!("{prefix}/api-key"), &h, None).await.json()["api_key"], key.as_str());
        assert_eq!(r.public("GET", &format!("{prefix}/config"), &h, None).await.json(), json!({ "public_url": null, "backup_url": null }));
        let q = r.public("GET", &format!("{prefix}/quota"), &h, None).await.json();
        assert_eq!(q, json!({ "limits": [], "providers": [] }));
        let u = r.public("GET", &format!("{prefix}/usage?period=month&tz=480"), &h, None).await.json();
        assert_eq!((&u["series"], &u["models"], &u["totals"]["total_tokens"], &u["previous"]), (&json!([]), &json!([]), &json!(0), &json!(null)));
    }
    assert_eq!(r.public("GET", "/v1/quota", &[("authorization", &bearer(&key))], None).await.json(), json!({ "limits": [], "providers": [] }));
    // x-api-key works like a bearer key
    assert_eq!(r.public("GET", "/v1/user/api-key", &[("x-api-key", &key)], None).await.status, StatusCode::OK);
    assert_eq!(r.public("GET", "/v1/user/usage", &[], None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.public("GET", "/user/usage", &[("authorization", "Bearer sk-nope")], None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.public("GET", "/user/usage?period=decade", &[("authorization", &bearer(&session))], None).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn users_change_their_password_with_the_current_one() {
    let r = Relay::start().await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let change = |cur: &str, new: &str| json!({ "current_password": cur, "new_password": new });
    assert_eq!(r.public("PUT", "/v1/user/password", &h, Some(change("wrong", "newpassword9"))).await.status, StatusCode::FORBIDDEN);
    assert_eq!(r.public("PUT", "/v1/user/password", &h, Some(change("bobpassword1", "short"))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.public("PUT", "/v1/user/password", &h, Some(change("bobpassword1", "newpassword9"))).await.status, StatusCode::NO_CONTENT);
    let old = r.public("POST", "/auth/login", &[], Some(json!({ "username": "bob", "password": "bobpassword1" }))).await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    let session = r.login("bob", "newpassword9").await;
    assert_eq!(r.public("PUT", "/user/password", &[("authorization", &bearer(&session))], Some(change("newpassword9", "bobpassword1"))).await.status, StatusCode::NO_CONTENT);
    r.login("bob", "bobpassword1").await;
}

#[tokio::test]
async fn users_rotate_their_key() {
    let r = Relay::start().await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let session = r.login("bob", "bobpassword1").await;
    let rotated = r.public("POST", "/v1/user/api-key/refresh", &[("authorization", &bearer(&key))], None).await;
    assert_eq!(rotated.status, StatusCode::OK);
    let new = rotated.json()["api_key"].as_str().unwrap().to_string();
    assert!(new.starts_with("sk-bob-relay-") && new != key);
    assert_eq!(r.public("GET", "/v1/models", &[("authorization", &bearer(&key))], None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.public("GET", "/v1/models", &[("authorization", &bearer(&new))], None).await.status, StatusCode::OK);
    // The page's session keeps working and sees the new key
    assert_eq!(r.public("GET", "/user/api-key", &[("authorization", &bearer(&session))], None).await.json()["api_key"], new.as_str());
    let again = r.public("POST", "/user/api-key/refresh", &[("authorization", &bearer(&session))], None).await;
    assert_ne!(again.json()["api_key"], new.as_str());
}

// ── Models ──

#[tokio::test]
async fn models_are_listed_under_provider_names_with_upstream_metadata() {
    let r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let list = r.public("GET", "/v1/models", &h, None).await.json();
    assert_eq!((list["object"].clone(), list["first_id"].clone(), list["last_id"].clone(), list["has_more"].clone()), (json!("list"), json!("fake/m1"), json!("fake/m2"), json!(false)));
    let m1 = &list["data"][0];
    assert_eq!((m1["id"].clone(), m1["context_length"].clone(), m1["owned_by"].clone(), m1["type"].clone(), m1["display_name"].clone()),
        (json!("fake/m1"), json!(1000), json!("fake"), json!("model"), json!("fake/m1")));
    assert_eq!(r.public("GET", "/models", &h, None).await.json(), list);
    assert_eq!(r.public("GET", "/v1/models/fake/m1", &h, None).await.json(), *m1);
    assert_eq!(r.public("GET", "/v1/models/fake/nope", &h, None).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn admins_add_models_and_declare_context_lengths() {
    let r = Relay::start().await;
    let id = r.provider("fake", &["good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let p = r.admin("PUT", &format!("/admin/providers/{id}"), Some(json!({
        "name": "fake", "base_url": format!("{}/v1", r.upstream.base), "user_agent": "test-agent", "models": "m1=5000, m3=7000 m4",
    }))).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.text);
    r.admin("POST", "/admin/catalog/refresh", None).await;

    let list = r.public("GET", "/v1/models", &h, None).await.json();
    let context = |id: &str| list["data"].as_array().unwrap().iter().find(|m| m["id"] == id).map(|m| m["context_length"].clone());
    // Declared lengths win over the upstream's; models it doesn't list are added
    assert_eq!([context("fake/m1"), context("fake/m2"), context("fake/m3"), context("fake/m4")],
        [Some(json!(5000)), Some(json!(null)), Some(json!(7000)), Some(json!(null))]);
}

// ── Relaying ──

#[tokio::test]
async fn chat_is_relayed_on_the_first_working_key_and_counted() {
    let r = Relay::start().await;
    r.provider("fake", &["bad", "good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/m1", "messages": [], "temperature": 0.2 }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "ok");

    // Listing models tried the bad key first and put it in cooldown, so chat goes straight to the good one
    let auths = |path: &str| r.upstream.seen(path).iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(auths("/v1/models")[..2], ["Bearer bad", "Bearer good"]);
    assert_eq!(auths("/v1/chat/completions"), ["Bearer good"]);
    let sent = &r.upstream.seen("/v1/chat/completions")[0];
    assert_eq!(sent.body, json!({ "model": "m1", "messages": [], "temperature": 0.2 }), "only the model name changes");
    assert_eq!(sent.headers["user-agent"], "test-agent");

    r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "m1", "messages": [] }))).await;
    assert_eq!(auths("/v1/chat/completions"), ["Bearer good", "Bearer good"], "bare upstream ids resolve too");

    let usage = r.public("GET", "/v1/user/usage?period=day&tz=0", &h, None).await.json();
    assert_eq!(brief(&usage["models"]), json!([{ "model": "fake/m1", "requests": 2, "total_tokens": 30 }]));
}

#[tokio::test]
async fn a_busy_key_is_waited_for_and_a_spent_one_set_aside() {
    let r = Relay::start().await;
    let id = r.provider("fake", &["spent", "busy2"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "fake/m1", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let auths: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert_eq!(auths, ["Bearer spent", "Bearer busy2", "Bearer busy2", "Bearer busy2"], "only the busy key is tried again");
    let keys = r.admin("GET", &format!("/admin/keys/{id}"), None).await.json();
    let cooling = |tail: &str| keys.as_array().unwrap().iter().find(|k| k["api_key"] == tail).unwrap()["status"]["cooling_secs"].as_u64().unwrap();
    assert!(cooling("…pent") > 1000, "a spent key waits for its quota");
    assert_eq!(cooling("…usy2"), 0);
    // While it cools, the spent key is left out
    r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "fake/m1", "messages": [] }))).await;
    assert_eq!(r.upstream.seen("/v1/chat/completions").len(), 5);

    // The admin reorders keys by priority
    let spent = keys.as_array().unwrap().iter().find(|k| k["api_key"] == "…pent").unwrap()["id"].as_i64().unwrap();
    let set = r.admin("PUT", &format!("/admin/keys/priority/{spent}"), Some(json!({ "priority": 9 }))).await;
    assert_eq!(set.json()["priority"], 9);
    let keys = r.admin("GET", &format!("/admin/keys/{id}"), None).await.json();
    assert_eq!(keys[1]["api_key"], "…pent");
    assert_eq!(r.admin("PUT", "/admin/keys/priority/999", Some(json!({ "priority": 1 }))).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_key_that_stays_busy_is_given_up_on_within_the_busy_wait() {
    let r = Relay::start().await;
    r.provider("fake", &["busyall"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let started = std::time::Instant::now();
    let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "fake/m1", "messages": [] }))).await;
    let waited = started.elapsed();
    assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.text);
    // The tests' busy wait is 4 s: tries at 0, 1 and 3 s, and no pause that would end past 4 s
    assert_eq!(r.upstream.seen("/v1/chat/completions").len(), 3);
    assert!(waited >= std::time::Duration::from_secs(3) && waited < std::time::Duration::from_secs(4), "{waited:?}");
}

/// A provider whose models include the fake upstream's slow ones, with one good key.
async fn slow_provider(r: &Relay) -> i64 {
    let p = r.admin("POST", "/admin/providers", Some(json!({
        "name": "fake", "base_url": format!("{}/v1", r.upstream.base), "user_agent": "t", "models": "slow, slow6",
    }))).await.json();
    let id = p["id"].as_i64().unwrap();
    assert_eq!(p["key_concurrency"], 0, "no cap unless asked");
    r.admin("POST", &format!("/admin/keys/{id}"), Some(json!({ "api_key": "good" }))).await;
    r.admin("POST", "/admin/catalog/refresh", None).await;
    id
}

#[tokio::test]
async fn a_capped_key_serves_its_cap_at_once_and_queues_the_rest() {
    use std::sync::atomic::Ordering;
    let r = Relay::start().await;
    let id = slow_provider(&r).await;
    let base = format!("{}/v1", r.upstream.base);
    let edit = |cap: Value| {
        let mut body = json!({ "name": "fake", "base_url": base, "user_agent": "t", "models": "slow, slow6" });
        if !cap.is_null() {
            body["key_concurrency"] = cap;
        }
        let (r, path) = (&r, format!("/admin/providers/{id}"));
        async move { r.admin("PUT", &path, Some(body)).await }
    };
    assert_eq!(edit(json!(-1)).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(edit(json!(1)).await.json()["key_concurrency"], 1);
    // Saving the provider without the field (as the admin page does) keeps the cap
    assert_eq!(edit(Value::Null).await.json()["key_concurrency"], 1);

    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let chat = |stream: bool| r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/slow", "messages": [], "stream": stream })));
    // Two at once on a key capped at one: the second waits its turn, the upstream never sees two
    let started = std::time::Instant::now();
    let (a, b) = tokio::join!(chat(false), chat(false));
    assert_eq!((a.status, b.status), (StatusCode::OK, StatusCode::OK), "{} {}", a.text, b.text);
    assert!(started.elapsed() >= std::time::Duration::from_millis(1200), "one after the other");
    // A stream holds its slot until it ends
    let (a, b) = tokio::join!(chat(true), chat(true));
    assert!(a.text.contains("[DONE]") && b.text.contains("[DONE]"));
    assert_eq!(common::SLOW_PEAK.load(Ordering::SeqCst), 1);
    assert_eq!(r.upstream.seen("/v1/chat/completions").len(), 4, "waiting for a slot sends nothing upstream");

    // A request still waiting when the total wait (5 s in tests) runs out gives up as rate limited
    let slow6 = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/slow6", "messages": [] })));
    let late = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let started = std::time::Instant::now();
        (chat(false).await, started.elapsed())
    };
    let (first, (second, waited)) = tokio::join!(slow6, late);
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS, "{}", second.text);
    assert!(waited >= std::time::Duration::from_secs(4) && waited < std::time::Duration::from_millis(5300), "{waited:?}");
    assert_eq!(r.upstream.seen("/v1/chat/completions").len(), 5);

    // Asked for through a group, the same wait doesn't move on to the group's next model
    let o = r.admin("POST", "/admin/providers", Some(json!({ "name": "o", "base_url": base, "user_agent": "t" }))).await.json();
    r.admin("POST", &format!("/admin/keys/{}", o["id"]), Some(json!({ "api_key": "other" }))).await;
    r.admin("POST", "/admin/catalog/refresh", None).await;
    group(&r, "g", json!(["fake/slow", "o/m1"])).await;
    let slow6 = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/slow6", "messages": [] })));
    let late = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "g", "messages": [] }))).await
    };
    let (first, second) = tokio::join!(slow6, late);
    assert_eq!((first.status, second.status), (StatusCode::OK, StatusCode::TOO_MANY_REQUESTS), "{}", second.text);
    let auths: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert!(!auths.contains(&"Bearer other".to_string()), "o/m1 is never asked");

    // Every slot came back
    let keys = r.admin("GET", &format!("/admin/keys/{id}"), None).await.json();
    assert_eq!(keys[0]["status"]["in_flight"], 0);
}

#[tokio::test]
async fn a_streamed_answer_that_breaks_off_gives_its_slot_back() {
    let r = Relay::start().await;
    let p = r.admin("POST", "/admin/providers", Some(json!({
        "name": "cc", "base_url": format!("{}/v1", r.upstream.base), "user_agent": "t", "models": "cut", "key_concurrency": 1,
    }))).await.json();
    r.admin("POST", &format!("/admin/keys/{}", p["id"]), Some(json!({ "api_key": "good" }))).await;
    r.admin("POST", "/admin/catalog/refresh", None).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    for _ in 0..2 {
        let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "cc/cut", "messages": [], "stream": true }))).await;
        assert_eq!(resp.status, StatusCode::OK);
    }
    assert_eq!(r.upstream.seen("/v1/chat/completions").len(), 2, "the second went straight through");
    let keys = r.admin("GET", &format!("/admin/keys/{}", p["id"]), None).await.json();
    assert_eq!(keys[0]["status"]["in_flight"], 0);
}

#[tokio::test]
async fn a_group_waits_for_a_busy_model_rather_than_move_on() {
    let r = Relay::start().await;
    r.provider("k", &["busyall"]).await;
    r.provider("b", &["good"]).await;
    group(&r, "auto", json!(["k/m1", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let started = std::time::Instant::now();
    let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "auto", "messages": [] }))).await;
    // Busy for the whole wait (4 s in tests): the client is told to retry, and b/m2 is never asked
    assert_eq!((resp.status, resp.json()["error"]["type"].clone()), (StatusCode::TOO_MANY_REQUESTS, json!("rate_limit_error")), "{}", resp.text);
    assert!(started.elapsed() >= std::time::Duration::from_secs(3));
    let auths: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert_eq!(auths, ["Bearer busyall"; 3]);
}

#[tokio::test]
async fn the_model_list_survives_a_restart_with_the_upstream_unreachable() {
    let mut r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let listed_before = r.upstream.seen("/v1/models").len();
    r.sql("UPDATE providers SET base_url = 'http://127.0.0.1:9/v1'").await;
    r.restart().await;
    // The refresh at start can't reach the upstream; the list saved before serves meanwhile
    let mut ids = vec![];
    for _ in 0..40 {
        let list = r.public("GET", "/v1/models", &[("authorization", &auth)], None).await.json();
        ids = list["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        if ids.contains(&"fake/m1".to_string()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(ids.contains(&"fake/m1".to_string()) && ids.contains(&"fake/m2".to_string()), "{ids:?}");
    // And a failed refresh is tried again within seconds, not at the usual ten minutes
    let base = format!("{}/v1", r.upstream.base);
    sqlx::query("UPDATE providers SET base_url = ?").bind(&base).execute(&r.app.state.db).await.unwrap();
    let mut listed = listed_before;
    for _ in 0..80 {
        listed = r.upstream.seen("/v1/models").len();
        if listed > listed_before {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(listed > listed_before, "the list was fetched again");
}

#[tokio::test]
async fn a_group_still_waits_when_its_busy_key_ran_out_of_time_before_another_key_failed() {
    let r = Relay::start().await;
    let k = r.provider("k", &["busyall", "flip"]).await;
    r.provider("b", &["good"]).await;
    let p = r.admin("GET", "/admin/providers", None).await.json();
    let mut body = p.as_array().unwrap().iter().find(|p| p["id"] == k).unwrap().clone();
    body["key_concurrency"] = json!(1);
    r.admin("PUT", &format!("/admin/providers/{k}"), Some(body)).await;
    group(&r, "g", json!(["k/m1", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    // The first request holds flip's only slot for 4.5 s; the second meanwhile finds busyall busy
    // until the busy wait (4 s) is over, then flip free but out of quota. Some key was only busy,
    // so the group still doesn't move on to b/m2
    let first = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "k/m1", "messages": [] })));
    let second = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "g", "messages": [] }))).await
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS, "{}", second.text);
    let auths: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert!(auths.iter().filter(|a| *a == "Bearer flip").count() == 2 && !auths.contains(&"Bearer good".to_string()), "{auths:?}");
}

#[tokio::test]
async fn a_group_moves_on_when_its_key_was_only_at_its_cap_and_then_turns_out_spent() {
    let r = Relay::start().await;
    let k = r.provider("k", &["flip"]).await;
    r.provider("b", &["good"]).await;
    let p = r.admin("GET", "/admin/providers", None).await.json();
    let mut body = p.as_array().unwrap().iter().find(|p| p["id"] == k).unwrap().clone();
    body["key_concurrency"] = json!(1);
    r.admin("PUT", &format!("/admin/providers/{k}"), Some(body)).await;
    group(&r, "g", json!(["k/m1", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    // The second request waits for flip's slot, then finds flip out of quota: no key of k/m1 is
    // left that could serve, so it isn't saturation, and b/m2 answers
    let first = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "k/m1", "messages": [] })));
    let second = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "g", "messages": [] }))).await
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!((first.status, second.status), (StatusCode::OK, StatusCode::OK), "{}", second.text);
    let auths: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert_eq!(auths, ["Bearer flip", "Bearer flip", "Bearer good"]);
}

#[tokio::test]
async fn a_group_moves_on_when_its_key_was_busy_and_then_turns_out_spent() {
    let r = Relay::start().await;
    r.provider("k", &["busy2spent"]).await;
    r.provider("b", &["good"]).await;
    group(&r, "g", json!(["k/m1", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "g", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let auths: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert_eq!(auths, ["Bearer busy2spent", "Bearer busy2spent", "Bearer good"]);
}

#[tokio::test]
async fn the_saved_model_list_serves_at_once_while_an_upstream_hangs() {
    let mut r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    // An upstream that takes connections and never answers, like one behind a dropped route
    let hang = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang_url = format!("http://{}/v1", hang.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = vec![];
        while let Ok((socket, _)) = hang.accept().await {
            held.push(socket);
        }
    });
    sqlx::query("UPDATE providers SET base_url = ?").bind(&hang_url).execute(&r.app.state.db).await.unwrap();
    r.restart().await;
    let started = std::time::Instant::now();
    let list = r.public("GET", "/v1/models", &[("authorization", &bearer(&key))], None).await.json();
    let ids: Vec<_> = list["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    assert!(ids.contains(&"fake/m1".to_string()), "{ids:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(1), "no wait for the hanging refresh");
}

/// A provider at `base` (no models listed there) offering `m1`, with one key.
async fn far_provider(r: &Relay, name: &str, base: &str) {
    let p = r.admin("POST", "/admin/providers", Some(json!({ "name": name, "base_url": base, "user_agent": "t", "models": "m1" }))).await.json();
    r.admin("POST", &format!("/admin/keys/{}", p["id"]), Some(json!({ "api_key": "good" }))).await;
    r.admin("POST", "/admin/catalog/refresh", None).await;
}

#[tokio::test]
async fn a_group_moves_on_only_when_a_model_stays_unreachable_for_the_whole_wait() {
    let r = Relay::start().await;
    far_provider(&r, "far", "http://127.0.0.1:9/v1").await;
    r.provider("b", &["good"]).await;
    group(&r, "g", json!(["far/m1", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    // Asked for by name, an unreachable model fails at once, as before
    let started = std::time::Instant::now();
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "far/m1", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::BAD_GATEWAY, "{}", resp.text);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    // Through a group it is tried again for the whole wait (4 s in tests), then b/m2 answers
    let started = std::time::Instant::now();
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "g", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    assert!(started.elapsed() >= std::time::Duration::from_secs(3), "{:?}", started.elapsed());
    let chats: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.body["model"].clone()).collect();
    assert_eq!(chats, [json!("m2")]);
}

#[tokio::test]
async fn a_group_stays_on_a_model_that_comes_back_within_the_wait() {
    let r = Relay::start().await;
    // A port nothing listens on yet; an upstream starts there two seconds in
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    far_provider(&r, "late", &format!("http://127.0.0.1:{port}/v1")).await;
    r.provider("b", &["good"]).await;
    group(&r, "g", json!(["late/m1", "b/m2"])).await;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(|| async {
            axum::Json(json!({ "choices": [{ "message": { "role": "assistant", "content": "late but here" } }], "usage": { "prompt_tokens": 1, "completion_tokens": 1 } }))
        }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        axum::serve(listener, app).await.unwrap();
    });
    let (_, key) = r.user("bob", "bobpassword1").await;
    let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "g", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "late but here");
    assert!(r.upstream.seen("/v1/chat/completions").is_empty(), "b/m2 is never asked");
}

#[tokio::test]
async fn a_refused_key_hands_over_to_the_next() {
    let r = Relay::start().await;
    // A key that lists models fine but is refused for chat
    let id = r.provider("fake", &["chatbad", "good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &bearer(&key))], Some(json!({ "model": "fake/m1", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK);
    let auths: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert_eq!(auths, ["Bearer chatbad", "Bearer good"]);
    let keys = r.admin("GET", &format!("/admin/keys/{id}"), None).await.json();
    let bad = keys.as_array().unwrap().iter().find(|k| k["api_key"] == "…tbad").unwrap();
    assert_eq!((bad["status"]["last_result"].clone(), bad["status"]["failed"].clone()), (json!("401"), json!(1)));
    assert!(bad["status"]["cooling_secs"].as_u64().unwrap() > 500);
}

#[tokio::test]
async fn streamed_chat_asks_for_usage_and_is_counted() {
    let r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/m1", "messages": [], "stream": true }))).await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.headers["content-type"], "text/event-stream");
    assert!(resp.text.contains("[DONE]"));
    assert_eq!(r.upstream.seen("/v1/chat/completions")[0].body["stream_options"], json!({ "include_usage": true }));
    // Tokens are written when the stream ends, off the request path
    let mut models = json!(null);
    for _ in 0..50 {
        models = r.public("GET", "/v1/user/usage?period=day", &h, None).await.json()["models"].clone();
        if models[0]["total_tokens"] == 24 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(models, json!([{ "model": "fake/m1", "requests": 1, "input_tokens": 20, "output_tokens": 4, "total_tokens": 24 }]));
}

#[tokio::test]
async fn anthropic_messages_go_to_the_anthropic_side_with_its_headers() {
    let r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let body = json!({ "model": "fake/m2", "max_tokens": 10, "messages": [] });
    let resp = r.public("POST", "/v1/messages", &[("x-api-key", &key), ("anthropic-beta", "tools-1")], Some(body)).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let seen = &r.upstream.seen("/v1/messages")[0];
    assert_eq!(seen.headers["x-api-key"], "good");
    assert_eq!(seen.headers["anthropic-version"], "2023-06-01");
    assert_eq!(seen.headers["anthropic-beta"], "tools-1");
    assert!(seen.headers.get("authorization").is_none());
    assert_eq!(seen.body["model"], "m2");
    let usage = r.public("GET", "/v1/user/usage", &[("x-api-key", &key)], None).await.json();
    assert_eq!(brief(&usage["models"]), json!([{ "model": "fake/m2", "requests": 1, "total_tokens": 5 }]));
}

#[tokio::test]
async fn failures_are_reported_without_the_upstream_body_and_not_counted() {
    let r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let dead = r.admin("POST", "/admin/providers", Some(json!({ "name": "dead", "base_url": format!("{}/v1", r.upstream.base), "user_agent": "t", "models": "x1" }))).await.json();
    let dead_id = dead["id"].as_i64().unwrap();
    r.admin("POST", &format!("/admin/keys/{dead_id}"), Some(json!({ "api_key": "bad" }))).await;
    r.admin("POST", "/admin/catalog/refresh", None).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];

    let refused = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "dead/x1", "messages": [] }))).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(refused.json()["error"]["type"], "api_error");
    assert!(!refused.text.contains("a@b.c"), "upstream errors can name the account");

    let unknown = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "nope", "messages": [] }))).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.json()["error"]["type"], "not_found_error");
    assert_eq!(r.public("POST", "/v1/chat/completions", &h, Some(json!({ "messages": [] }))).await.status, StatusCode::BAD_REQUEST);

    let usage = r.public("GET", "/v1/user/usage", &h, None).await.json();
    assert_eq!(usage["models"], json!([]));
}

#[tokio::test]
async fn limits_stop_requests_and_show_on_the_quota() {
    let r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let (id, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    assert_eq!(r.admin("POST", "/admin/limits", Some(json!({ "user_id": id, "model": "fake/nope", "max_requests": 0 }))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.admin("POST", "/admin/limits", Some(json!({ "user_id": id, "window_secs": 0 }))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    let blocked = r.admin("POST", "/admin/limits", Some(json!({ "user_id": id, "model": "fake/m2", "max_requests": 0 }))).await;
    assert_eq!(blocked.status, StatusCode::OK);
    r.admin("POST", "/admin/limits", Some(json!({ "user_id": id, "window_secs": 18000, "max_tokens": 20 }))).await;

    let no = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/m2", "messages": [] }))).await;
    assert_eq!(no.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(no.json()["error"]["type"], "rate_limit_error");
    assert_eq!(r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/m1", "messages": [] }))).await.status, StatusCode::OK);
    assert_eq!(r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/m1", "messages": [] }))).await.status, StatusCode::OK);
    // 30 tokens used against a cap of 20
    assert_eq!(r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "fake/m1", "messages": [] }))).await.status, StatusCode::TOO_MANY_REQUESTS);

    let limits = r.public("GET", "/v1/quota", &h, None).await.json()["limits"].clone();
    let shape: Vec<_> = limits.as_array().unwrap().iter().map(|l| (l["model"].clone(), l["window_secs"].clone(), l["max_requests"].clone(), l["max_tokens"].clone(), l["used"].clone())).collect();
    assert_eq!(shape, vec![
        (json!("*"), json!(18000), json!(-1), json!(20), json!({ "requests": 2, "total_tokens": 30 })),
        (json!("fake/m2"), json!(86400), json!(0), json!(-1), json!({ "requests": 0, "total_tokens": 0 })),
    ]);
    let all = r.admin("GET", "/admin/limits", None).await.json();
    assert_eq!(all.as_array().unwrap().len(), 2);
    let lid = all[0]["id"].as_i64().unwrap();
    assert_eq!(r.admin("DELETE", &format!("/admin/limits/{lid}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(r.admin("GET", "/admin/limits", None).await.json().as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_provider_limit_covers_all_its_models() {
    let r = Relay::start().await;
    r.provider("fake", &["good"]).await;
    let (id, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    assert_eq!(r.admin("POST", "/admin/limits", Some(json!({ "user_id": id, "model": "nope/*", "max_requests": 0 }))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Two requests a day across every fake model, whichever one they go to
    assert_eq!(r.admin("POST", "/admin/limits", Some(json!({ "user_id": id, "model": "fake/*", "max_requests": 2 }))).await.status, StatusCode::OK);
    for (model, status) in [("fake/m1", StatusCode::OK), ("fake/m2", StatusCode::OK), ("fake/m1", StatusCode::TOO_MANY_REQUESTS), ("fake/m2", StatusCode::TOO_MANY_REQUESTS)] {
        assert_eq!(r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": model, "messages": [] }))).await.status, status, "{model}");
    }
    let limits = r.public("GET", "/v1/quota", &h, None).await.json()["limits"].clone();
    assert_eq!((limits[0]["model"].clone(), limits[0]["used"]["requests"].clone()), (json!("fake/*"), json!(2)));
}

#[tokio::test]
async fn files_are_for_admins_only() {
    let r = Relay::start().await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let resp = r.public("GET", "/v1/files", &[("authorization", &bearer(&key))], None).await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    let yao = r.admin("GET", "/admin/users", None).await.json()[0]["api_key"].as_str().unwrap().to_string();
    let bad_id = r.lan("GET", "/v1/files/..%2Fsecrets", &[("authorization", &bearer(&yao))], None).await;
    assert_eq!(bad_id.status, StatusCode::BAD_REQUEST);
    // No Kimi provider here
    assert_eq!(r.lan("GET", "/v1/files", &[("authorization", &bearer(&yao))], None).await.status, StatusCode::NOT_FOUND);
}

// ── Usage over periods ──

#[tokio::test]
async fn usage_is_bucketed_by_the_viewers_calendar() {
    let r = Relay::start().await;
    let (id, key) = r.user("bob", "bobpassword1").await;
    // Times relative to "now" in UTC+8, written in UTC as the relay stores them
    let local = "datetime('now', '+480 minutes')";
    let at = |local_expr: &str| format!("datetime({local_expr}, '-480 minutes')");
    let row = |model: &str, tokens: i64, when: String| format!(
        "INSERT INTO usage_logs (user_id, model, input_tokens, output_tokens, created_at) VALUES ({id}, '{model}', {tokens}, 0, {when})");
    r.sql(&row("a/x", 100, at(local))).await;
    r.sql(&row("b/y", 10, at(&format!("datetime({local}, 'start of day', '+30 minutes')")))).await;
    for _ in 0..3 {
        r.sql(&row("a/x", 1000, at(&format!("datetime({local}, 'start of month', '+12 hours')")))).await;
    }
    r.sql(&row("a/x", 7, at(&format!("datetime({local}, 'start of year', '+12 hours')")))).await;
    r.sql(&row("a/x", 9, at(&format!("datetime({local}, '-1 year')")))).await;

    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let requests = |v: &serde_json::Value| v["series"].as_array().unwrap().iter().map(|b| b["requests"].as_i64().unwrap()).sum::<i64>();
    let day = r.public("GET", "/v1/user/usage?period=day&tz=480", &h, None).await.json();
    let month = r.public("GET", "/v1/user/usage?period=month&tz=480", &h, None).await.json();
    let year = r.public("GET", "/v1/user/usage?period=year&tz=480", &h, None).await.json();
    // Early in a month or year the planted rows can coincide; the counts only grow outward
    // On the 1st, the month's planted rows are today's too: today counts what the month's bucket for today does
    let today = &day["series"][0]["bucket"].as_str().unwrap()[..10];
    let month_today = month["series"].as_array().unwrap().iter().filter(|b| b["bucket"] == today).map(|b| b["requests"].as_i64().unwrap()).sum::<i64>();
    assert!(requests(&day) >= 2 && requests(&day) == month_today, "{day} {month}");
    assert!(requests(&month) >= 5 && requests(&year) >= requests(&month) && requests(&year) <= 6, "{month} {year}");
    assert!(day["series"][0]["bucket"].as_str().unwrap().ends_with(" 00"), "{day}");
    assert!(brief(&day["models"]).as_array().unwrap().contains(&json!({ "model": "b/y", "requests": 1, "total_tokens": 10 })), "{day}");
    // Viewed from UTC, 00:30 in UTC+8 is 16:30 the day before: in UTC's today only while UTC is
    // still on that day (00:00–08:00 in UTC+8)
    let utc_day = r.public("GET", "/v1/user/usage?period=day&tz=0", &h, None).await.json();
    let in_utc_today = day["from"].as_i64().unwrap() + 30 * 60 >= utc_day["from"].as_i64().unwrap();
    assert_eq!(utc_day["models"].as_array().unwrap().iter().any(|m| m["model"] == "b/y"), in_utc_today, "{utc_day}");

    let admin = r.admin("GET", "/admin/usage?period=day&tz=480", None).await.json();
    assert!(admin["rows"].as_array().unwrap().len() == 2, "{admin}");
    assert_eq!(admin["rows"][0]["username"], "bob");
    assert_eq!(r.admin("GET", "/admin/usage", None).await.status, StatusCode::OK);
    let week = r.admin("GET", "/admin/usage?period=week&tz=480", None).await.json();
    assert!(requests(&week) >= 2 && requests(&week) <= requests(&year), "{week}");
    assert_eq!(week["to"].as_i64().unwrap() - week["from"].as_i64().unwrap(), 7 * 86400);
    assert_eq!(week["step"], "day");
}

/// `models` entries without the input/output split
fn brief(models: &serde_json::Value) -> serde_json::Value {
    models.as_array().unwrap().iter()
        .map(|m| json!({ "model": m["model"], "requests": m["requests"], "total_tokens": m["total_tokens"] }))
        .collect()
}

#[tokio::test]
async fn usage_ranges_split_filter_and_compare() {
    let r = Relay::start().await;
    let (bob, key) = r.user("bob", "bobpassword1").await;
    let (amy, _) = r.user("amy", "amypassword1").await;
    // 2026-01-01 00:00 UTC, and rows an hour, a day and a month after it
    let t0: i64 = 1767225600;
    let row = |user: i64, model: &str, input: i64, output: i64, at: i64| format!(
        "INSERT INTO usage_logs (user_id, model, input_tokens, output_tokens, created_at) VALUES ({user}, '{model}', {input}, {output}, datetime({at}, 'unixepoch'))");
    r.sql(&row(bob, "kimi/k3", 100, 10, t0 + 3600)).await;
    r.sql(&row(bob, "kimi/k2", 200, 20, t0 + 3600)).await;
    r.sql(&row(bob, "ark/a", 300, 30, t0 + 86400 + 60)).await;
    r.sql(&row(amy, "kimi/k3", 1000, 100, t0 + 3600)).await;
    r.sql(&row(bob, "kimi/k3", 5, 5, t0 - 3600)).await;

    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let get = |q: String| { let h = h; let r = &r; async move { r.public("GET", &format!("/v1/user/usage?{q}"), &h, None).await } };

    // Two days at UTC: picked by hour, split by provider
    let u = get(format!("from={t0}&to={}&tz=0&group=provider", t0 + 2 * 86400)).await.json();
    assert_eq!(u["step"], "hour");
    assert_eq!(u["totals"], json!({ "requests": 3, "input_tokens": 600, "output_tokens": 60, "total_tokens": 660 }));
    let series: Vec<_> = u["series"].as_array().unwrap().iter().map(|b| (b["bucket"].as_str().unwrap(), b["group"].as_str().unwrap(), b["total_tokens"].as_i64().unwrap())).collect();
    assert_eq!(series, [("2026-01-01 01", "kimi", 330), ("2026-01-02 00", "ark", 330)]);
    assert_eq!(u["present_models"], json!(["ark/a", "kimi/k2", "kimi/k3"]));
    assert_eq!(u["present_users"], json!([]), "a user sees no one else");
    assert_eq!(u["models"][0]["model"], "ark/a");

    // By day in UTC+8; one provider; against the day before
    let u = get(format!("from={}&to={}&tz=480&step=day&model=kimi/*&compare_from={}&compare_to={}", t0, t0 + 2 * 86400, t0 - 86400, t0)).await.json();
    let series: Vec<_> = u["series"].as_array().unwrap().iter().map(|b| (b["bucket"].as_str().unwrap(), b["group"].as_str().unwrap(), b["requests"].as_i64().unwrap())).collect();
    assert_eq!(series, [("2026-01-01", "", 2)]);
    assert_eq!(u["previous"]["total_tokens"], 10);
    assert_eq!(u["present_models"], json!(["ark/a", "kimi/k2", "kimi/k3"]), "choices ignore the model filter");
    // One model exactly
    let u = get(format!("from={t0}&to={}&model=kimi/k3", t0 + 86400)).await.json();
    assert_eq!(u["totals"]["total_tokens"], 110);

    // Users can't look at others, nor split by user
    for q in [format!("from={t0}&to={}&group=user", t0 + 86400), format!("from={t0}&to={}&user={amy}", t0 + 86400)] {
        assert_eq!(get(q).await.status, StatusCode::BAD_REQUEST);
    }
    // Ranges must be sane and charts bounded
    for q in [format!("from={t0}"), format!("from={t0}&to={t0}"), format!("from={t0}&to={}&step=hour", t0 + 40 * 86400), format!("from={t0}&to={}&compare_from=1", t0 + 86400)] {
        assert_eq!(get(q.clone()).await.status, StatusCode::BAD_REQUEST, "{q}");
    }
    assert_eq!(get(format!("from={t0}&to={}", t0 + 40 * 86400)).await.json()["step"], "day");
    assert_eq!(get(format!("from={t0}&to={}", t0 + 400 * 86400)).await.json()["step"], "month");

    // The admin sees everyone, split by user, or one user
    let a = r.admin("GET", &format!("/admin/usage?from={t0}&to={}&group=user", t0 + 86400), None).await.json();
    let groups: Vec<_> = a["series"].as_array().unwrap().iter().map(|b| (b["group"].as_str().unwrap(), b["total_tokens"].as_i64().unwrap())).collect();
    assert_eq!(groups, [("amy", 1100), ("bob", 330)]);
    assert_eq!(a["present_users"], json!([{ "id": amy, "username": "amy" }, { "id": bob, "username": "bob" }]));
    assert_eq!(a["rows"][0]["username"], "amy");
    let a = r.admin("GET", &format!("/admin/usage?from={t0}&to={}&user={amy}", t0 + 86400), None).await.json();
    assert_eq!(a["totals"]["total_tokens"], 1100);
    assert_eq!(a["present_users"].as_array().unwrap().len(), 2, "user choices ignore the user filter");
}

/// The admin's list of recorded calls, once it holds `n` (records are written in the background).
async fn recorded(r: &Relay, n: usize) -> Value {
    for _ in 0..100 {
        let list = r.admin("GET", "/admin/requests", None).await.json();
        if list.as_array().unwrap().len() >= n {
            return list;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("fewer than {n} calls recorded");
}

#[tokio::test]
async fn every_call_is_recorded_in_full_unless_the_user_opts_out() {
    let r = Relay::start().await;
    r.provider("fake", &["spent", "good"]).await;
    let (user_id, key) = r.user("bob", "bobpassword1").await;
    let auth = [("authorization", bearer(&key)), ("user-agent", "pi/1".to_string())];
    let auth: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let system = "You are a careful agent. ".repeat(20);
    let question = json!({ "role": "user", "content": "Explain the key pool. ".repeat(10) });
    let turn1 = json!({ "model": "fake/m1", "messages": [{ "role": "system", "content": system }, question] });
    let resp = r.public("POST", "/v1/chat/completions", &auth, Some(turn1)).await;
    assert_eq!(resp.status, StatusCode::OK);

    let list = recorded(&r, 1).await;
    let call = &list[0];
    assert_eq!((call["user_id"].as_i64(), call["username"].clone(), call["model"].clone(), call["provider"].clone()), (Some(user_id), json!("bob"), json!("fake/m1"), json!("fake")));
    assert_eq!((call["status"].clone(), call["key"].clone(), call["entry"].clone(), call["client_ip"].clone()), (json!(200), json!("good"), json!("tunnel"), json!("198.51.100.1")));
    assert_eq!((call["input_tokens"].clone(), call["output_tokens"].clone(), call["complete"].clone(), call["content"].clone()), (json!(10), json!(5), json!(true), json!(true)));
    let detail = r.admin("GET", &format!("/admin/requests/{}", call["id"]), None).await.json();
    // The request as sent upstream, with its shared parts back in place
    assert_eq!(detail["request"], r.upstream.seen("/v1/chat/completions").last().unwrap().body);
    assert!(detail["response"].as_str().unwrap().contains("\"ok\""));
    assert_eq!(detail["user_agent"], "pi/1");
    assert!(detail["headers"].get("authorization").is_none(), "credentials aren't kept");
    let attempts: Vec<_> = detail["attempts"].as_array().unwrap().iter().map(|a| (a["key"].clone(), a["status"].clone(), a["failure"].clone())).collect();
    assert_eq!(attempts, [(json!("pent"), json!(429), json!("OutOfQuota")), (json!("good"), json!(200), Value::Null)]);

    // The next turn resends the conversation; only the new message is stored anew
    let parts = r.admin("GET", "/admin/requests/stats", None).await.json()["parts"].as_i64().unwrap();
    assert_eq!(parts, 2);
    let answer = json!({ "role": "assistant", "content": "The pool tries keys in priority order. ".repeat(5) });
    let turn2 = json!({ "model": "fake/m1", "stream": true, "messages": [{ "role": "system", "content": system }, question, answer] });
    assert_eq!(r.public("POST", "/v1/chat/completions", &auth, Some(turn2)).await.status, StatusCode::OK);
    let list = recorded(&r, 2).await;
    assert_eq!((list[0]["stream"].clone(), list[0]["input_tokens"].clone(), list[0]["complete"].clone()), (json!(true), json!(20), json!(true)));
    assert_eq!(r.admin("GET", "/admin/requests/stats", None).await.json()["parts"], 3);
    let detail = r.admin("GET", &format!("/admin/requests/{}", list[0]["id"]), None).await.json();
    assert_eq!(detail["request"]["messages"][2], answer);
    assert!(detail["response"].as_str().unwrap().starts_with("data: "));

    // The relay's own refusals are recorded too
    let unknown = r.public("POST", "/v1/chat/completions", &auth, Some(json!({ "model": "nope", "messages": [] }))).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    let list = recorded(&r, 3).await;
    assert_eq!((list[0]["status"].clone(), list[0]["error"].clone()), (json!(404), json!("Unknown model nope")));

    // Opted out: what a call was is still recorded, not what it said
    assert_eq!(r.public("GET", "/v1/user/recording", &auth, None).await.json()["content"], true);
    let off = r.public("PUT", "/v1/user/recording", &auth, Some(json!({ "content": false }))).await;
    assert_eq!(off.json()["content"], false);
    r.public("POST", "/v1/chat/completions", &auth, Some(json!({ "model": "fake/m1", "messages": [question] }))).await;
    let list = recorded(&r, 4).await;
    assert_eq!((list[0]["content"].clone(), list[0]["input_tokens"].clone()), (json!(false), json!(10)));
    let detail = r.admin("GET", &format!("/admin/requests/{}", list[0]["id"]), None).await.json();
    assert_eq!((detail["request"].clone(), detail["response"].clone()), (Value::Null, Value::Null));

    // Filters, paging and the export
    let errors = r.admin("GET", "/admin/requests?status=error", None).await.json();
    assert_eq!(errors.as_array().unwrap().len(), 1);
    let page = r.admin("GET", &format!("/admin/requests?limit=2&before={}", list[1]["id"]), None).await.json();
    assert_eq!(page.as_array().unwrap().iter().map(|c| c["id"].clone()).collect::<Vec<_>>(), [list[2]["id"].clone(), list[3]["id"].clone()]);
    let export = r.admin("GET", &format!("/admin/requests/export?user={user_id}&model=fake/*"), None).await;
    let lines: Vec<Value> = export.text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1]["request"]["messages"][2], answer);
    // The estimate counts the requests and responses, which the export adds its metadata to
    let size = r.admin("GET", &format!("/admin/requests/export/size?user={user_id}&model=fake/*"), None).await.json();
    let bytes = size["bytes"].as_u64().unwrap() as usize;
    assert!(bytes > 0 && bytes < export.text.len(), "{bytes} vs {}", export.text.len());
    // Users can't see the record
    assert_eq!(r.lan("GET", "/admin/requests", &auth, None).await.status, StatusCode::UNAUTHORIZED);
}

// ── Model groups ──

/// Providers on the fake upstream for group tests: `a` has only a spent key (429), `b` a good
/// one, `dead` a refused one (401), and `c` a good key with the models `overloaded` (529) and `cut`.
async fn group_providers(r: &Relay) {
    r.provider("a", &["spent"]).await;
    r.provider("b", &["good"]).await;
    for (name, key, models) in [("dead", "bad", "x1"), ("c", "good", "overloaded, cut, badreq")] {
        let p = r.admin("POST", "/admin/providers", Some(json!({ "name": name, "base_url": format!("{}/v1", r.upstream.base), "user_agent": "t", "models": models }))).await.json();
        r.admin("POST", &format!("/admin/keys/{}", p["id"]), Some(json!({ "api_key": key }))).await;
    }
    r.admin("POST", "/admin/catalog/refresh", None).await;
}

async fn group(r: &Relay, name: &str, models: Value) -> Value {
    let g = r.admin("POST", "/admin/groups", Some(json!({ "name": name, "models": models }))).await;
    assert_eq!(g.status, StatusCode::OK, "{}", g.text);
    g.json()
}

#[tokio::test]
async fn admins_manage_model_groups_and_clients_see_them() {
    let r = Relay::start().await;
    group_providers(&r).await;
    let g = group(&r, "auto", json!("a/m1, b/m2\nzhipu/glm-5.3")).await;
    assert_eq!((g["models"].clone(), g["unknown"].clone()), (json!(["a/m1", "b/m2", "zhipu/glm-5.3"]), json!(["zhipu/glm-5.3"])));
    // Taken names, catalog ids, groups as members, bad names and empty lists are refused
    assert_eq!(r.admin("POST", "/admin/groups", Some(json!({ "name": "auto", "models": ["b/m1"] }))).await.status, StatusCode::CONFLICT);
    for bad in [json!({ "name": "b/m1", "models": ["a/m1"] }), json!({ "name": "two", "models": ["auto"] }), json!({ "name": "a b<", "models": ["a/m1"] }), json!({ "name": "empty", "models": "" })] {
        assert_eq!(r.admin("POST", "/admin/groups", Some(bad.clone())).await.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let id = g["id"].as_i64().unwrap();
    let edited = r.admin("PUT", &format!("/admin/groups/{id}"), Some(json!({ "name": "auto", "models": ["b/m2", "a/m1"] }))).await.json();
    assert_eq!(edited["models"], json!(["b/m2", "a/m1"]));
    assert_eq!(r.admin("GET", "/admin/groups", None).await.json()[0]["models"], json!(["b/m2", "a/m1"]));

    let (_, key) = r.user("bob", "bobpassword1").await;
    let h = [("authorization", bearer(&key))];
    let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let models = r.public("GET", "/v1/models", &h, None).await.json();
    assert_eq!((models["data"][0]["id"].clone(), models["data"][0]["models"].clone()), (json!("auto"), json!(["b/m2", "a/m1"])));
    assert_eq!(r.public("GET", "/v1/models/auto", &h, None).await.json()["owned_by"], "relay");
    // A group's context length is its members' smallest, and absent if any member doesn't say (m2 doesn't)
    assert_eq!(models["data"][0].get("context_length"), None);
    group(&r, "small", json!(["a/m1", "b/m1"])).await;
    assert_eq!(r.public("GET", "/v1/models/small", &h, None).await.json()["context_length"], json!(1000));

    assert_eq!(r.admin("DELETE", &format!("/admin/groups/{id}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "auto", "messages": [] }))).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_group_moves_on_when_a_model_cannot_serve() {
    let r = Relay::start().await;
    group_providers(&r).await;
    group(&r, "auto", json!(["a/m1", "b/m2"])).await;
    group(&r, "busy", json!(["c/overloaded", "b/m1"])).await;
    let (user_id, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];

    // a/m1's only key is out of quota (429): b/m2 answers, under its own name upstream
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "auto", "messages": [], "temperature": 0.1 }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let chats = r.upstream.seen("/v1/chat/completions");
    let tried: Vec<_> = chats.iter().map(|s| (s.headers["authorization"].to_str().unwrap().to_string(), s.body["model"].clone())).collect();
    assert_eq!(tried, [("Bearer spent".into(), json!("m1")), ("Bearer good".into(), json!("m2"))]);
    assert_eq!(chats[1].body, json!({ "model": "m2", "messages": [], "temperature": 0.1 }));

    // An upstream that is overloaded (529) hands over too; a suffix like [1m] finds the group
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "busy[1m]", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let last: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().skip(2).map(|s| s.body["model"].clone()).collect();
    assert_eq!(last, [json!("overloaded"), json!("m1")]);

    // Anthropic Messages and Responses go through groups too
    let refused_first = group(&r, "anth", json!(["dead/x1", "b/m2"])).await;
    assert_eq!(refused_first["name"], "anth");
    let m = r.public("POST", "/v1/messages", &[("x-api-key", &key)], Some(json!({ "model": "anth", "max_tokens": 5, "messages": [] }))).await;
    assert_eq!(m.status, StatusCode::OK, "{}", m.text);
    let seen: Vec<_> = r.upstream.seen("/v1/messages").iter().map(|s| (s.headers["x-api-key"].to_str().unwrap().to_string(), s.body["model"].clone())).collect();
    // dead's key was refused listing models, so it is set aside and the group skips dead/x1
    assert_eq!(seen, [("good".into(), json!("m2"))]);
    let resp = r.public("POST", "/v1/responses", &h, Some(json!({ "model": "anth", "input": "hi" }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    assert_eq!(r.upstream.seen("/v1/responses").last().unwrap().body["model"], "m2");

    // Usage counts the model that served, and notes the group; failed tries don't count
    let mut rows: Vec<(String, Option<String>)> = vec![];
    for _ in 0..50 {
        rows = sqlx::query_as("SELECT model, via_group FROM usage_logs WHERE user_id = ? ORDER BY id").bind(user_id).fetch_all(&r.app.state.db).await.unwrap();
        if rows.len() >= 4 { break; }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let g = |m: &str, v: &str| (m.to_string(), Some(v.to_string()));
    assert_eq!(rows, [g("b/m2", "auto"), g("b/m1", "busy"), g("b/m2", "anth"), g("b/m2", "anth")]);

    // The record keeps the group asked for, the model that served, and every try
    let list = recorded(&r, 4).await;
    let first = list.as_array().unwrap().iter().find(|c| c["model"] == "auto").unwrap();
    assert_eq!((first["provider"].clone(), first["upstream_model"].clone(), first["status"].clone(), first["key"].clone()), (json!("b"), json!("m2"), json!(200), json!("good")));
    let detail = r.admin("GET", &format!("/admin/requests/{}", first["id"]), None).await.json();
    let attempts: Vec<_> = detail["attempts"].as_array().unwrap().iter().map(|a| (a["model"].clone(), a["status"].clone())).collect();
    assert_eq!(attempts, [(json!("a/m1"), json!(429)), (json!("b/m2"), json!(200))]);
    assert_eq!(detail["request"]["model"], "m2");

    // Now a/m1's only key is set aside: the group goes straight to b/m2, sending a/m1 nothing,
    // while a/m1 asked for by name still tries its key as a last resort
    let n = r.upstream.seen("/v1/chat/completions").len();
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "auto", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "a/m1", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS, "{}", resp.text);
    let tried: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().skip(n).map(|s| s.headers["authorization"].to_str().unwrap().to_string()).collect();
    assert_eq!(tried, ["Bearer good", "Bearer spent"]);
}

#[tokio::test]
async fn a_group_whose_models_all_fail_says_why_each_did() {
    let r = Relay::start().await;
    group_providers(&r).await;
    group(&r, "auto", json!(["a/m1", "dead/x1", "c/overloaded", "zhipu/glm-5.3"])).await;
    group(&r, "limited", json!(["a/m1"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "auto", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::BAD_GATEWAY, "{}", resp.text);
    let message = resp.json()["error"]["message"].as_str().unwrap().to_string();
    assert_eq!(message, "Every model in group auto failed: a/m1: all keys unavailable (last upstream status 429); \
        dead/x1: no usable key, none tried (last upstream status 401); c/overloaded: upstream answered 529; zhipu/glm-5.3: not in the model list");
    assert!(!resp.text.contains("a@b.c") && !resp.text.contains("overloaded\"}"), "upstream bodies stay out");
    // Rate limited everywhere reads as a rate limit
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "limited", "messages": [] }))).await;
    assert_eq!((resp.status, resp.json()["error"]["type"].clone()), (StatusCode::TOO_MANY_REQUESTS, json!("rate_limit_error")));
    // Nothing was counted, and the failure is recorded with its reasons
    assert_eq!(r.public("GET", "/v1/user/usage", &h, None).await.json()["models"], json!([]));
    let list = recorded(&r, 2).await;
    let call = list.as_array().unwrap().iter().find(|c| c["model"] == "auto").unwrap();
    assert_eq!((call["status"].clone(), call["error"].clone()), (json!(502), json!(message)));
}

#[tokio::test]
async fn a_group_does_not_switch_once_a_stream_has_started() {
    let r = Relay::start().await;
    group_providers(&r).await;
    group(&r, "auto", json!(["c/cut", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let resp = r.public("POST", "/v1/chat/completions", &[("authorization", &auth)], Some(json!({ "model": "auto", "messages": [], "stream": true }))).await;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(resp.broken, "the break reaches the client");
    assert!(resp.text.contains("half"));
    let models: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.body["model"].clone()).collect();
    assert_eq!(models, [json!("cut")], "no second model");
}

#[tokio::test]
async fn names_that_are_not_groups_behave_as_before() {
    let r = Relay::start().await;
    group_providers(&r).await;
    group(&r, "auto", json!(["c/overloaded", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];
    // The upstream's own answer is passed on, not switched
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "c/overloaded", "messages": [] }))).await;
    assert_eq!(resp.status.as_u16(), 529);
    assert!(resp.text.contains("overloaded"));
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "a/m1", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp.json()["error"]["message"], "All upstream keys are unavailable (last upstream status 429)");
    let models: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().map(|s| s.body["model"].clone()).collect();
    assert_eq!(models, [json!("overloaded"), json!("m1")]);
    let ok = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "b/m2", "messages": [] }))).await;
    assert_eq!(ok.status, StatusCode::OK);
}

#[tokio::test]
async fn an_expired_plan_hands_over_like_a_spent_key_but_a_bad_request_does_not() {
    let r = Relay::start().await;
    group_providers(&r).await;
    for (name, key) in [("ark", "expired"), ("ark2", "expired")] {
        let p = r.admin("POST", "/admin/providers", Some(json!({ "name": name, "base_url": format!("{}/v1", r.upstream.base), "user_agent": "t", "models": "code" }))).await.json();
        r.admin("POST", &format!("/admin/keys/{}", p["id"]), Some(json!({ "api_key": key }))).await;
    }
    r.admin("POST", "/admin/catalog/refresh", None).await;
    group(&r, "mid", json!(["ark/code", "b/m2"])).await;
    group(&r, "strict", json!(["c/badreq", "b/m2"])).await;
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];

    // An expired subscription (400) moves the group on, over both APIs
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "mid", "messages": [] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let m = r.public("POST", "/v1/messages", &[("x-api-key", &key)], Some(json!({ "model": "mid", "max_tokens": 5, "messages": [] }))).await;
    assert_eq!(m.status, StatusCode::OK, "{}", m.text);
    // The expired key is set aside for half an hour (a provider's only key is still tried, as before)
    let keys = r.admin("GET", "/admin/keys/5", None).await.json();
    assert!(keys[0]["status"]["cooling_secs"].as_u64().unwrap() > 1000, "{keys}");

    // Alone, it reads as unavailable keys, without the upstream's body
    let alone = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "ark2/code", "messages": [] }))).await;
    assert_eq!(alone.status, StatusCode::BAD_REQUEST);
    assert_eq!(alone.json()["error"]["message"], "All upstream keys are unavailable (last upstream status 400)");

    // A plain bad request is the client's to fix: passed on as it is, no other model tried
    let bad = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "strict", "messages": [] }))).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(bad.text.contains("field required"), "{}", bad.text);
    let after_bad: Vec<_> = r.upstream.seen("/v1/chat/completions").iter().rev().take(1).map(|s| s.body["model"].clone()).collect();
    assert_eq!(after_bad, [json!("badreq")]);
}

#[tokio::test]
async fn chat_completions_reach_an_anthropic_only_provider_through_translation() {
    let r = Relay::start().await;
    let p = r.admin("POST", "/admin/providers", Some(json!({ "name": "ink", "base_url": "", "anthropic_base_url": r.upstream.base, "user_agent": "t", "models": "mini" }))).await.json();
    r.admin("POST", &format!("/admin/keys/{}", p["id"]), Some(json!({ "api_key": "good" }))).await;
    assert_eq!(r.admin("POST", "/admin/catalog/refresh", None).await.json(), json!(["ink/mini"]));
    let (_, key) = r.user("bob", "bobpassword1").await;
    let auth = bearer(&key);
    let h = [("authorization", auth.as_str())];

    // A tool call, whole
    let tools = json!([{ "type": "function", "function": { "name": "move_arm", "parameters": { "type": "object" } } }]);
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "ink/mini", "tools": tools, "messages": [{ "role": "system", "content": "robot" }, { "role": "user", "content": "go" }] }))).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let c = resp.json();
    assert_eq!(c["choices"][0]["message"]["tool_calls"][0]["function"], json!({ "name": "move_arm", "arguments": "{\"x\":1}" }));
    assert_eq!((c["choices"][0]["finish_reason"].clone(), c["choices"][0]["message"]["reasoning_content"].clone()), (json!("tool_calls"), json!("use it")));
    let sent = r.upstream.seen("/v1/messages");
    assert_eq!(sent[0].headers["x-api-key"], "good");
    assert_eq!((sent[0].body["model"].clone(), sent[0].body["system"].clone(), sent[0].body["tools"][0]["name"].clone()), (json!("mini"), json!([{ "type": "text", "text": "robot" }]), json!("move_arm")));
    assert!(r.upstream.seen("/v1/chat/completions").is_empty());

    // Streamed, counted from the translated usage
    let resp = r.public("POST", "/v1/chat/completions", &h, Some(json!({ "model": "ink/mini", "stream": true, "messages": [{ "role": "user", "content": "hi" }] }))).await;
    assert_eq!((resp.status, resp.headers["content-type"].to_str().unwrap()), (StatusCode::OK, "text/event-stream"));
    assert!(resp.text.contains("\"content\":\"ok\"") && resp.text.contains("\"reasoning_content\":\"hm\"") && resp.text.ends_with("data: [DONE]\n\n"), "{}", resp.text);
    let mut models = json!(null);
    for _ in 0..50 {
        models = r.public("GET", "/v1/user/usage?period=day", &h, None).await.json()["models"].clone();
        if models[0]["requests"] == 2 && models[0]["total_tokens"] == 21 { break; }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(brief(&models), json!([{ "model": "ink/mini", "requests": 2, "total_tokens": 21 }]));

    // Anthropic clients go straight through
    let m = r.public("POST", "/v1/messages", &[("x-api-key", &key)], Some(json!({ "model": "ink/mini", "max_tokens": 5, "messages": [] }))).await;
    assert_eq!(m.json()["content"][0]["text"], "ok");
}
