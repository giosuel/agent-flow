//! People: the admin, invites, devices, profiles and settings.

use super::*;
use crate::q;

/// The way in (the owner, 2026-11-25: D-273, D-274): `sudo flow server setup` makes the admin,
/// `invite` someone new, `add-device` a link for a new device; setup again makes the admin anew.
/// Each link page only shows itself; using the link signs in (here with the link itself: the test
/// server's plain http can't do passkeys).
#[tokio::test]
async fn people_get_in_with_setup_invite_and_device_links() {
    let s = TestServer::start().await;
    let ask = |req: serde_json::Value| {
        let state = s.state.clone();
        async move { crate::web::admin_socket::test_link(&state, req).await }
    };
    let secret = |v: &serde_json::Value| v["url"].as_str().unwrap().rsplit('/').next().unwrap().to_owned();
    let cookie_of =
        |res: &reqwest::Response| res.headers()[SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    let whoami = |cookie: String| {
        let s = &s;
        async move {
            // The welcome page works before someone picked their name; nothing else does.
            let res = s.http.get(s.url("/welcome")).header(COOKIE, &cookie).send().await.unwrap();
            res.status()
        }
    };
    assert!(ask(json!({"request": "invite"})).await.is_err(), "nobody to invite from yet");
    assert!(ask(json!({"request": "add_passkey"})).await.unwrap_err().to_string().contains("add-device"));

    // Setup makes the admin.
    let v = ask(json!({"request": "setup"})).await.unwrap();
    assert!(v["url"].as_str().unwrap().contains("/setup/af_lnk_") && v["again"] == false, "{v}");
    let setup = secret(&v);
    let page = s.http.get(s.url(&format!("/setup/{setup}"))).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Set up AgentFlow") && page.contains("You'll be this AgentFlow's admin"), "{page}");
    assert!(page.contains("Sign in with this link"), "no passkeys on plain http: {page}");
    // The link is for /setup/ only: the wrong page refuses it and leaves it unused.
    let wrong = s.http.post(s.url(&format!("/device/{setup}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(wrong.status(), StatusCode::GONE);
    let res = s.http.post(s.url(&format!("/setup/{setup}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let admin_cookie = cookie_of(&res);
    assert_eq!(whoami(admin_cookie.clone()).await, StatusCode::OK);
    let again = s.http.post(s.url(&format!("/setup/{setup}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(again.status(), StatusCode::GONE, "it works once");
    let admin = s.db.run(async |c| crate::people::admin(c).await).await.unwrap().unwrap();
    assert!(admin.admin && admin.username.is_none());

    // An invite makes someone new, who isn't the admin.
    let v = ask(json!({"request": "invite"})).await.unwrap();
    assert!(v["url"].as_str().unwrap().contains("/invite/"), "{v}");
    let invite = secret(&v);
    let page = s.http.get(s.url(&format!("/invite/{invite}"))).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("You're invited") && page.contains("This invite works once, until"), "{page}");
    let res = s.http.post(s.url(&format!("/invite/{invite}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()["location"], "/welcome?next=/settings?add_passkey=1", "who are you first");
    let mira_cookie = cookie_of(&res);
    let everyone = s.db.run(async |c| crate::people::list(c).await).await.unwrap();
    assert_eq!(everyone.len(), 2);
    let mira = everyone.iter().find(|p| !p.admin).unwrap().clone();
    assert_eq!(mira.invited_by, Some(admin.id));

    // Only the admin's invites work: one made by someone else is refused and stays unused.
    let forged =
        s.db.run(async move |c| {
            auth::create_login_link(c, auth::purpose::INVITE, None, Some(mira.id), auth::INVITE_MINUTES).await
        })
        .await
        .unwrap();
    let res = s.http.post(s.url(&format!("/invite/{forged}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(s.db.run(async |c| crate::people::list(c).await).await.unwrap().len(), 2, "nobody new");

    // A device link for someone named signs in as them; an unknown name is refused.
    s.db.run(async move |c| Ok(q!("UPDATE people SET username = 'mira' WHERE id = ?1", mira.id).exec(c).await?))
        .await
        .unwrap();
    assert!(ask(json!({"request": "add_device", "username": "nobody"})).await.is_err());
    let v = ask(json!({"request": "add_device", "username": "Mira"})).await.unwrap();
    assert_eq!(v["person"], "mira");
    let device = secret(&v);
    let page = s.http.get(s.url(&format!("/device/{device}"))).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Add this device") && page.contains("<strong>mira</strong>"), "{page}");

    // People can't touch each other's browsers.
    let admin_sessions: Vec<i64> =
        s.db.run(async move |c| {
            q!("SELECT id FROM web_sessions WHERE person_id = ?1", admin.id)
                .col(c)
                .await
                .map(|v| v.into_iter().map(anyhow::Ok))?
                .collect::<Result<_, _>>()
        })
        .await
        .unwrap();
    let res = s
        .http
        .post(s.url(&format!("/settings/sessions/{}/end", admin_sessions[0])))
        .header(COOKIE, &mira_cookie)
        .header(ORIGIN, &s.base)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND, "not mira's browser");
    assert_eq!(whoami(admin_cookie.clone()).await, StatusCode::OK);

    // Setup again needs the admin typed back, and signs out the admin's browsers when it's used.
    assert!(ask(json!({"request": "setup", "confirm": "mira"})).await.is_err());
    let v = ask(json!({"request": "setup", "confirm": "yes"})).await.unwrap();
    assert_eq!(v["again"], true);
    let page = s.http.get(s.url(&format!("/setup/{}", secret(&v)))).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("This makes a new passkey for <strong>the admin</strong>"), "{page}");
    let res = s.http.post(s.url(&format!("/setup/{}", secret(&v)))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_ne!(whoami(admin_cookie).await, StatusCode::OK, "the admin's old browser is signed out");
    assert_eq!(whoami(cookie_of(&res)).await, StatusCode::OK);
    assert_eq!(whoami(mira_cookie).await, StatusCode::OK, "the others stay");
    assert_eq!(s.db.run(async |c| crate::people::list(c).await).await.unwrap().len(), 2, "still the same admin");

    // An expired link shows that it expired.
    let old =
        s.db.run(async move |c| {
            auth::create_login_link(c, auth::purpose::DEVICE, Some(mira.id), None, auth::LINK_MINUTES).await
        })
        .await
        .unwrap();
    s.db.run(async |c| Ok(q!("UPDATE login_links SET expires_at = 0 WHERE used_at IS NULL").exec(c).await?))
        .await
        .unwrap();
    let res = s.http.get(s.url(&format!("/device/{old}"))).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::GONE);
    assert!(res.text().await.unwrap().contains("doesn't work any more"));
    let log = s.log_summaries().await;
    assert!(log.iter().any(|l| l.contains("An invite was made on the server, as root")), "{log:?}");
    assert!(log.iter().any(|l| l.contains("invite link refused")), "{log:?}");
}

/// The first sign-in's step 2 (D-270): someone new picks a username, an email and an icon before
/// anything else opens.
#[tokio::test]
async fn someone_new_says_who_they_are_first() {
    let s = TestServer::start().await;
    let admin = s.admin().await;
    let mira = s
        .db
        .run(async move |c| crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()).await)
        .await
        .unwrap();
    let cookie = s.cookie_for(mira).await;
    let res = s
        .http
        .get(s.url("/p/vinculum?tab=notes"))
        .header(COOKIE, &cookie)
        .header("accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()["location"], "/welcome?next=/p/vinculum");
    let page = owner_page(&s, &cookie, "/welcome?next=/p/vinculum").await;
    assert!(page.contains("Welcome! Who are you?") && page.contains(r#"name="next" value="/p/vinculum""#), "{page}");
    assert_eq!(page.matches(r#"name="icon""#).count(), 15, "the 15 icons");
    // The icon the preview shows is the one picked, so Continue goes through as it is.
    assert!(page.contains(r#"src="/static/avatars/owl.svg" alt="" data-pv-icon"#), "{page}");
    assert_eq!(page.matches(" checked").count(), 1, "{page}");
    assert!(page.contains(r#"value="owl" checked"#), "{page}");
    let post = |form: Vec<(&'static str, &'static str)>| {
        let (s, cookie) = (&s, cookie.clone());
        async move {
            s.http
                .post(s.url("/welcome"))
                .header(COOKIE, &cookie)
                .header(ORIGIN, &s.base)
                .form(&form)
                .send()
                .await
                .unwrap()
        }
    };
    let res = post(vec![("username", "giosuel"), ("email", "m@x.org"), ("icon", "fox"), ("next", "/p/vinculum")]).await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "taken");
    assert!(res.text().await.unwrap().contains("already called"));
    let res = post(vec![("username", "Mira"), ("email", "m@x.org"), ("icon", "fox"), ("next", "//evil.example")]).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()["location"], "/", "only paths on this site");
    let p = s.db.run(async move |c| crate::people::get(c, mira).await).await.unwrap().unwrap();
    assert_eq!((p.username.as_deref(), p.email.as_str(), p.icon.as_str()), (Some("mira"), "m@x.org", "fox"));
    let res = s.http.get(s.url("/")).header(COOKIE, &cookie).header("accept", "text/html").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "everything opens now");
}

/// You and the others (D-270, D-272, D-273, D-274): your icon at the top right with your own
/// settings; Settings › Profile, Passkeys' link for another device, People with the admin's
/// invites and sign-in links, and withdrawing a link.
#[tokio::test]
async fn settings_for_you_and_the_people() {
    let s = TestServer::start().await;
    let admin = s.admin().await;
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/").await;
    let header = &page[page.find("<header").unwrap()..page.find("</header>").unwrap()];
    assert!(header.contains(r#"<details class="me-menu" data-menu>"#) && header.contains("me@giosuel.ch"), "{header}");
    assert!(header.contains("/static/avatars/owl.svg") && header.contains(">Sign out<"), "{header}");
    let foot = &page[page.find("<footer").unwrap()..];
    assert!(!foot.contains("Sign out"), "Sign out moved to the menu: {foot}");

    // Profile.
    let profile = owner_page(&s, &cookie, "/settings?s=profile").await;
    assert!(profile.contains(r#"value="giosuel""#) && profile.contains(r#"value="owl" checked"#), "{profile}");
    let post = |path: &'static str, form: Vec<(&'static str, &'static str)>, cookie: String| {
        let s = &s;
        async move {
            s.http.post(s.url(path)).header(COOKIE, &cookie).header(ORIGIN, &s.base).form(&form).send().await.unwrap()
        }
    };
    let res = post(
        "/settings/profile",
        vec![("username", "gio"), ("email", "me@giosuel.ch"), ("icon", "fox")],
        cookie.clone(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let me = s.db.run(async move |c| crate::people::get(c, admin).await).await.unwrap().unwrap();
    assert_eq!((me.username.as_deref(), me.icon.as_str()), (Some("gio"), "fox"));

    // A link for another device of your own, with its QR code.
    let res = post("/settings/passkeys/link", vec![], cookie.clone()).await;
    let text = res.text().await.unwrap();
    assert!(text.contains("/device/af_lnk_") && text.contains(r#"<svg class="qr""#), "{text}");

    // People: the admin invites.
    let people = owner_page(&s, &cookie, "/settings?s=people").await;
    assert!(people.contains("Invite someone") && people.contains("only you, the admin, can invite"), "{people}");
    let res = post("/settings/people/invite", vec![], cookie.clone()).await;
    let text = res.text().await.unwrap();
    let at = text.find("/invite/af_lnk_").expect("the invite link");
    let secret: String = text[at + 8..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    assert!(text.contains("An invite, not used yet"), "{text}");
    let id: i64 = s
        .db
        .run(async |c| q!("SELECT rowid FROM login_links WHERE purpose = 'invite' AND used_at IS NULL").one(c).await)
        .await
        .unwrap();

    // Someone who isn't the admin sees the people, but can't invite or withdraw the admin's invite.
    let mira =
        s.db.run(async move |c| {
            let m = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()).await?;
            crate::people::set_profile(c, m, "mira", "m@x.org", "frog").await?;
            Ok(m)
        })
        .await
        .unwrap();
    let mira_cookie = s.cookie_for(mira).await;
    let theirs = owner_page(&s, &mira_cookie, "/settings?s=people").await;
    assert!(theirs.contains("only the admin, gio, invites people") && !theirs.contains("Invite someone"), "{theirs}");
    assert_eq!(post("/settings/people/invite", vec![], mira_cookie.clone()).await.status(), StatusCode::FORBIDDEN);
    let withdraw = format!("/settings/links/{id}/withdraw");
    let w: &'static str = Box::leak(withdraw.into_boxed_str());
    assert_eq!(post(w, vec![], mira_cookie.clone()).await.status(), StatusCode::NOT_FOUND);
    // The admin's sign-in link for mira.
    let path: &'static str = Box::leak(format!("/settings/people/{mira}/link").into_boxed_str());
    let text = post(path, vec![], cookie.clone()).await.text().await.unwrap();
    assert!(text.contains("A sign-in link for mira") && text.contains("/device/af_lnk_"), "{text}");
    assert_eq!(post(path, vec![], mira_cookie).await.status(), StatusCode::FORBIDDEN, "only the admin");

    // Withdrawn, the invite stops working.
    assert_eq!(post(w, vec![], cookie.clone()).await.status(), StatusCode::SEE_OTHER);
    let res = s.http.get(s.url(&format!("/invite/{secret}"))).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::GONE);
}

/// What the security review of People found (2026-11-25), fixed: setup links bound to the state
/// they were made for, setting up again voiding the admin's links and devices, login CSRF on the
/// link pages, /login/link only for sign-in links, removing people, names that can't pass for
/// someone else, and `next` kept on this site.
#[tokio::test]
async fn the_review_of_people_holds() {
    let s = TestServer::start().await;
    let ask = |req: serde_json::Value| {
        let state = s.state.clone();
        async move { crate::web::admin_socket::test_link(&state, req).await.unwrap() }
    };
    let secret = |v: &serde_json::Value| v["url"].as_str().unwrap().rsplit('/').next().unwrap().to_owned();
    let post = |path: String, origin: &'static str| {
        let s = &s;
        async move {
            let origin = if origin.is_empty() { s.base.clone() } else { origin.to_owned() };
            s.http.post(s.url(&path)).header(ORIGIN, origin).send().await.unwrap()
        }
    };

    // Two setup links before there's an admin: the first used makes the admin, the other stops.
    let early = secret(&ask(json!({"request": "setup"})).await);
    let first = secret(&ask(json!({"request": "setup"})).await);
    assert_eq!(post(format!("/setup/{first}"), "").await.status(), StatusCode::SEE_OTHER);
    assert_eq!(post(format!("/setup/{early}"), "").await.status(), StatusCode::GONE, "voided");
    let admin = s.db.run(async |c| crate::people::admin(c).await).await.unwrap().unwrap().id;
    s.db.run(async move |c| crate::people::set_profile(c, admin, "giosuel", "me@giosuel.ch", "owl").await)
        .await
        .unwrap();

    // A setup link made for the first setup doesn't reset the admin made since.
    let stale =
        s.db.run(async |c| auth::create_login_link(c, auth::purpose::SETUP, None, None, auth::LINK_MINUTES).await)
            .await
            .unwrap();
    assert_eq!(post(format!("/setup/{stale}"), "").await.status(), StatusCode::BAD_REQUEST);

    // Setting up again voids the admin's own links and push devices.
    let mine = secret(&ask(json!({"request": "add_device"})).await);
    s.db.run(async move |c| {
        q!("INSERT INTO push_subscriptions (endpoint, p256dh, auth, device, created_at, person_id) VALUES ('https://web.push.apple.com/x', 'k', 'a', 'd', 0, ?1)", admin).exec(c).await
    })
    .await
    .unwrap();
    let again = secret(&ask(json!({"request": "setup", "confirm": "giosuel"})).await);
    assert_eq!(post(format!("/setup/{again}"), "").await.status(), StatusCode::SEE_OTHER);
    assert_eq!(post(format!("/device/{mine}"), "").await.status(), StatusCode::GONE, "the admin's device link went");
    let devices = s.db.run(async move |c| crate::push::devices(c, admin).await).await.unwrap();
    assert!(devices.is_empty(), "and their devices' notifications");

    // Another site can't post a link for a browser (login CSRF); ours can.
    let link = secret(&ask(json!({"request": "add_device"})).await);
    assert_eq!(post(format!("/device/{link}"), "https://evil.example").await.status(), StatusCode::FORBIDDEN);
    // /login/link takes only sign-in links: a device link is refused there and stays unused.
    assert_eq!(post(format!("/login/link/{link}"), "").await.status(), StatusCode::GONE);
    assert_eq!(post(format!("/device/{link}"), "").await.status(), StatusCode::SEE_OTHER);

    // The admin removes someone: their browser is signed out, they can't come back.
    let mira =
        s.db.run(async move |c| {
            let m = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()).await?;
            crate::people::set_profile(c, m, "mira", "m@x.org", "frog").await?;
            Ok(m)
        })
        .await
        .unwrap();
    let mira_cookie = s.cookie_for(mira).await;
    let admin_cookie = s.cookie_for(admin).await;
    let res = s
        .http
        .post(s.url(&format!("/settings/people/{admin}/remove")))
        .header(COOKIE, &admin_cookie)
        .header(ORIGIN, &s.base)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST, "not the admin");
    let res = s
        .http
        .post(s.url(&format!("/settings/people/{mira}/remove")))
        .header(COOKIE, &admin_cookie)
        .header(ORIGIN, &s.base)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let res = s.http.get(s.url("/welcome")).header(COOKIE, &mira_cookie).send().await.unwrap();
    assert_ne!(res.status(), StatusCode::OK, "signed out");
    assert!(s.db.run(async move |c| crate::people::get(c, mira).await).await.unwrap().is_none());

    // Names that would pass for someone else.
    let (ok_stand_in, ok_project) =
        s.db.run(async move |c| {
            let x = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()).await?;
            Ok((
                crate::people::set_profile(c, x, "person-3", "x@x.org", "fox").await.is_err(),
                crate::projects::create(c, "giosuel", "Giosuel", "owner").await.is_err(),
            ))
        })
        .await
        .unwrap();
    assert!(ok_stand_in && ok_project);

    // `next` stays on this site: a tab can't turn it into another site.
    let res = s
        .http
        .post(s.url("/welcome"))
        .header(COOKIE, &admin_cookie)
        .header(ORIGIN, &s.base)
        .form(&[("username", "giosuel"), ("email", "me@giosuel.ch"), ("icon", "owl"), ("next", "/\t/evil.example")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()["location"], "/");
}

/// The admin with a profile, and mira, a second person. Returns (admin, mira).
pub(super) async fn two_people(s: &TestServer) -> (i64, i64) {
    let admin = s.admin().await;
    let mira =
        s.db.run(async move |c| {
            let m = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()).await?;
            crate::people::set_profile(c, m, "mira", "m@x.org", "frog").await?;
            Ok(m)
        })
        .await
        .unwrap();
    (admin, mira)
}

/// The tokens a person approved stop working when the admin removes that person (the second
/// review), and the Remove confirmation names them first.
#[tokio::test]
async fn a_removed_persons_tokens_stop_working() {
    let s = TestServer::start().await;
    let (admin, mira) = two_people(&s).await;
    let mira_cookie = s.cookie_for(mira).await;
    let admin_cookie = s.cookie_for(admin).await;
    // Asks (with a token or without), mira approves in her browser, and flow fetches the token.
    let approved = |body: Value, bearer: Option<String>| {
        let (s, cookie) = (&s, mira_cookie.clone());
        async move {
            let mut req = s.http.post(s.url("/api/approvals")).json(&body);
            if let Some(b) = &bearer {
                req = req.bearer_auth(b);
            }
            let asked: Value = req.send().await.unwrap().json().await.unwrap();
            let code = asked["code"].as_str().unwrap_or_else(|| panic!("{asked}")).to_owned();
            let res = s
                .http
                .post(s.url(&format!("/approve/{code}")))
                .header(COOKIE, &cookie)
                .header(ORIGIN, &s.base)
                .form(&[("decision", "approve")])
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "mira, not the admin, approves");
            let polled: Value = s
                .http
                .post(s.url("/api/approvals/poll"))
                .json(&json!({"poll": asked["poll"]}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            polled["result"]["token"].as_str().unwrap_or_else(|| panic!("{polled}")).to_owned()
        }
    };
    let device = approved(json!({"action": "connect", "machine": "mira@laptop"}), None).await;
    let consultant = approved(
        json!({"action": "token_create", "machine": "mira@laptop", "args": {"kind": "admin", "name": "helper"}}),
        Some(device.clone()),
    )
    .await;
    let status = |token: String| {
        let s = &s;
        async move { s.http.get(s.url("/api/status")).bearer_auth(token).send().await.unwrap().status() }
    };
    assert_eq!(status(device.clone()).await, StatusCode::OK);
    assert_eq!(status(consultant.clone()).await, StatusCode::OK);
    // A token nobody approved in a browser (from before approvers were kept) stays.
    let old = s.token(TokenKind::Device, None).await;
    // A setup code mira made and nobody used yet goes with her.
    s.token(TokenKind::Project, Some("vinculum")).await;
    let mira_actor = signed_in(&s, mira).await;
    let code =
        s.db.run(async move |c| {
            let p = crate::projects::require(c, "vinculum").await?;
            crate::onboard::new_setup_code(c, p.id, &mira_actor).await
        })
        .await
        .unwrap();
    let people = owner_page(&s, &admin_cookie, "/settings?s=people").await;
    let cut = "What they approved stops working and has to be connected again: the machine mira@laptop, the admin \
               token &#34;helper&#34;.";
    assert!(people.contains(cut), "{people}");
    let tokens = owner_page(&s, &admin_cookie, "/settings?s=agents").await;
    assert!(tokens.contains("approved by mira"), "{tokens}");

    let res = s
        .http
        .post(s.url(&format!("/settings/people/{mira}/remove")))
        .header(COOKIE, &admin_cookie)
        .header(ORIGIN, &s.base)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(status(device).await, StatusCode::UNAUTHORIZED, "the machine mira connected is cut off with her");
    assert_eq!(status(consultant).await, StatusCode::UNAUTHORIZED, "and the admin token she approved");
    assert_eq!(status(old).await, StatusCode::OK, "a token without an approver stays");
    let redeemed = s.db.run(async move |c| crate::onboard::redeem_setup_code(c, &code, "x@y").await.map(|_| ())).await;
    assert!(redeemed.is_err(), "her unused setup code is void");
}

/// A person as a request of theirs carries them: signed in, in a browser of their own.
async fn signed_in(s: &TestServer, person: i64) -> Actor {
    let limits = s.state.limits();
    s.db.run(async move |c| {
        let secret = auth::create_session(c, person, "passkey", &limits, None, None).await?;
        Ok(auth::session_actor(c, &secret, &limits).await?.expect("signed in a moment ago"))
    })
    .await
    .unwrap()
}

/// A request under way while its person is removed, or the admin set up again, makes nothing
/// (the review of the fix): the cookie was checked before, and the removal has already revoked
/// what it found, so a token or setup code made after it would stay for good.
#[tokio::test]
async fn a_request_that_straddles_the_removal_makes_nothing() {
    use crate::approvals::create;
    use crate::approvals::decide;
    use crate::approvals::execute;
    let s = TestServer::start().await;
    let (admin, mira) = two_people(&s).await;
    let agent_secret = s.token(TokenKind::Project, Some("vinculum")).await;
    let (mira_actor, admin_actor) = (signed_in(&s, mira).await, signed_in(&s, admin).await);
    let again = signed_in(&s, admin).await;
    s.db.run(async move |c| {
        let tokens = async |c: &mut crate::sql::Conn| -> anyhow::Result<i64> {
            q!("SELECT count(*) FROM tokens WHERE approved_by IS NOT NULL").one(c).await
        };
        let codes = async |c: &mut crate::sql::Conn| -> anyhow::Result<i64> {
            q!("SELECT count(*) FROM setup_codes WHERE made_by IS NOT NULL").one(c).await
        };
        let vinculum = crate::projects::require(c, "vinculum").await?.id;
        // Every way a request makes a token: approved by mira, and done after she's gone.
        let asked = [
            ("connect", json!({})),
            ("token_create", json!({"kind": "admin", "name": "helper"})),
            ("token_create", json!({"kind": "project", "project": "vinculum"})),
            ("project_create", json!({"name": "Lituus", "slug": "lituus", "folder": "/home/mira/lituus"})),
            ("builder_create", json!({"name": "hq"})),
        ];
        let mut approved = Vec::new();
        for (action, args) in &asked {
            let (code, _) = create(c, action, args, "mira@laptop", "", None).await?;
            approved.push(decide(c, &code, true, Some(mira)).await?);
        }
        crate::people::remove(c, mira).await?;
        for a in &approved {
            let e = execute(c, a, &mira_actor).await.expect_err(&a.action);
            assert!(format!("{e:#}").contains("nothing was made"), "{}: {e:#}", a.action);
        }
        assert_eq!(tokens(c).await?, 0, "a token was made for someone removed");
        assert!(crate::projects::get(c, "lituus").await?.is_none(), "the project stayed without its token");
        assert!(crate::onboard::new_setup_code(c, vinculum, &mira_actor).await.is_err());
        assert_eq!(codes(c).await?, 0, "a setup code was made for someone removed");
        assert!(auth::create_token_by(c, TokenKind::Device, "mira@laptop", None, Some(mira)).await.is_err());
        // Rotate reaches only a token whose file is in the token folder (T-190).
        let here = tempfile::tempdir()?;
        crate::tokens::write_token_file_here(&here.path().join("vinculum.token"), &agent_secret)?;
        let agent: i64 = q!("SELECT id FROM tokens WHERE kind = 'project' ORDER BY id LIMIT 1").one(c).await?;
        let e = crate::tokens::rotate(c, agent, here.path(), &mira_actor).await.expect_err("Rotate");
        assert!(format!("{e:#}").contains("nothing was made"), "Rotate: {e:#}");

        // The admin set up again isn't removed: the browser that approved is signed out.
        let (code, _) = create(c, "connect", &json!({}), "gio@lost", "", None).await?;
        let a = decide(c, &code, true, Some(admin)).await?;
        crate::people::reset_admin(c, admin).await?;
        assert!(execute(c, &a, &admin_actor).await.is_err(), "made from a browser signed out by the setup");
        assert!(crate::onboard::new_setup_code(c, vinculum, &again).await.is_err(), "every browser of theirs");
        assert_eq!((tokens(c).await?, codes(c).await?), (0, 0));
        // A device link made in Settings would sign whoever holds that browser in as the admin.
        let links = async |c: &mut crate::sql::Conn| -> anyhow::Result<i64> {
            q!("SELECT count(*) FROM login_links").one(c).await
        };
        let before = links(c).await?;
        let device = async |c: &mut crate::sql::Conn, by: &Actor| {
            auth::create_login_link_as(c, auth::purpose::DEVICE, Some(admin), by, auth::LINK_MINUTES).await
        };
        assert!(device(c, &again).await.is_err(), "a device link from a browser signed out by the setup");
        assert!(
            auth::create_login_link_as(c, auth::purpose::INVITE, None, &again, auth::INVITE_MINUTES).await.is_err()
        );
        assert!(device(c, &mira_actor).await.is_err(), "and none for someone removed");
        assert_eq!(links(c).await?, before, "a link was left behind");
        // Signed in anew, the admin approves as before.
        let limits = auth::SessionLimits { idle_ms: 60_000, max_ms: 60_000 };
        let secret = auth::create_session(c, admin, "passkey", &limits, None, None).await?;
        let anew = auth::session_actor(c, &secret, &limits).await?.unwrap();
        let (code, _) = create(c, "connect", &json!({}), "gio@new", "", None).await?;
        let a = decide(c, &code, true, Some(admin)).await?;
        assert!(execute(c, &a, &anew).await?["token"].is_string());
        crate::onboard::new_setup_code(c, vinculum, &anew).await?;
        device(c, &anew).await?;
        assert_eq!((tokens(c).await?, codes(c).await?, links(c).await?), (1, 1, before + 1));
        Ok(())
    })
    .await
    .unwrap();
}

/// What a person does on the pages is recorded with their name, not as "owner" (the second
/// review).
#[tokio::test]
async fn what_a_person_does_carries_their_name() {
    let s = TestServer::start().await;
    let (_, mira) = two_people(&s).await;
    let cookie = s.cookie_for(mira).await;
    s.token(TokenKind::Project, Some("vinculum")).await;
    let post = |path: String, form: Vec<(&'static str, String)>| {
        let (s, cookie) = (&s, cookie.clone());
        async move {
            let res =
                s.http.post(s.url(&path)).header(COOKIE, &cookie).header(ORIGIN, &s.base).form(&form).send().await;
            let res = res.unwrap();
            assert_eq!(res.status(), StatusCode::SEE_OTHER, "{path}");
        }
    };

    // The handbook.
    let text = "# MACHINE\n\nThe server.\n\n## Ports\n\nUse 10.0.8.1 or 127.0.0.1.\n";
    post("/handbook".into(), vec![("f", "MACHINE.md".into()), ("base_rev", "1".into()), ("text", text.into())]).await;
    let author: String =
        s.db.run(async |c| Ok(q!("SELECT author FROM handbook_revs ORDER BY id DESC LIMIT 1").one(c).await?))
            .await
            .unwrap();
    assert_eq!(author, "mira", "the handbook's revision");

    // Archiving a project.
    post("/p/vinculum/status".into(), vec![("status", "archived".into())]).await;
    let actor: String =
        s.db.run(async |c| Ok(q!("SELECT actor FROM events ORDER BY seq DESC LIMIT 1").one(c).await?)).await.unwrap();
    assert_eq!(actor, "mira", "the project's event");

    // Cancelling a job from its page (02-6).
    let job =
        s.db.run(async |c| {
            let b = crate::config::BuildServer { name: "hq-v-people".into(), ..Default::default() };
            crate::remote::add_daemon(c, &b).await?;
            let p = crate::projects::require(c, "vinculum").await?;
            crate::remote::create(
                c,
                &crate::remote::NewJob {
                    name: "Tests".into(),
                    server: "hq-v-people".into(),
                    project_id: p.id,
                    actor: "vinculum".into(),
                    command: vec!["true".into()],
                    ..Default::default()
                },
            )
            .await
        })
        .await
        .unwrap();
    crate::remote::reload(&s.state).await;
    post(format!("/machines/jobs/{job}/cancel"), vec![]).await;
    let reason = s.db.run(async move |c| Ok(crate::remote::get(c, job).await?.unwrap().reason)).await.unwrap();
    assert_eq!(reason, "cancelled by mira", "the job's reason");
}

/// A pressed button's news is by whoever pressed it.
#[tokio::test]
async fn a_button_press_names_who_pressed() {
    let s = TestServer::start().await;
    let (_, mira) = two_people(&s).await;
    let cookie = s.cookie_for(mira).await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let dir = tempfile::tempdir().unwrap();
    let (ok, r) =
        mcp_tool(&s, &token, &sess, "add_release", json!({"tag": "v0.1.0", "title": "First", "tag_button": false}))
            .await;
    assert!(ok, "{r}");
    let button = json!({"record": "R-1", "label": "Say hi", "kind": "other", "command": "true", "workdir": dir.path().display().to_string()});
    let (ok, b) = mcp_tool(&s, &token, &sess, "add_button", button).await;
    assert!(ok, "{b}");
    let (aid, hash): (i64, String) =
        s.db.run(async |c| {
            let id: i64 = q!("SELECT id FROM actions ORDER BY id DESC LIMIT 1").one(c).await?;
            Ok((id, crate::actions::get(c, id).await?.unwrap().hash()))
        })
        .await
        .unwrap();
    let res = s
        .http
        .post(s.url(&format!("/actions/{aid}/run")))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("hash", hash.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let (summary, actor): (String, String) =
        s.db.run(async |c| {
            q!("SELECT summary, actor FROM events WHERE kind LIKE 'action.%' AND kind != 'action.added' ORDER BY seq DESC LIMIT 1").row(c).await.and_then(|r| -> anyhow::Result<_> { let r = &r; Ok((r.get(0)?, r.get(1)?)) })
        })
        .await
        .unwrap();
    assert_eq!(actor, "mira", "{summary}");
}

/// A username that was someone's stays theirs (the second review): what they did carries it.
#[tokio::test]
async fn a_used_username_isnt_given_to_someone_else() {
    let s = TestServer::start().await;
    let (admin, mira) = two_people(&s).await;
    s.db.run(async move |c| {
        use crate::people::{create, remove, set_profile};
        // mira renames herself: what she wrote before still says "mira".
        set_profile(c, mira, "mira-k", "m@x.org", "frog").await?;
        let x = create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()).await?;
        assert!(set_profile(c, x, "mira", "x@x.org", "fox").await.is_err(), "her old name went to someone else");
        assert!(crate::projects::create(c, "mira", "Mira", "t").await.is_err(), "or to a project's agent");
        // She may take her own old name back.
        assert!(set_profile(c, mira, "mira", "m@x.org", "frog").await.is_ok(), "her own old name");
        // Removed, her name isn't free either, and the refusal is in plain words.
        remove(c, mira).await?;
        let e = set_profile(c, x, "mira", "x@x.org", "fox").await.expect_err("a removed person's name");
        assert!(format!("{e:#}").contains("was someone's name here before"), "{e:#}");
        assert!(crate::projects::create(c, "mira", "Mira", "t").await.is_err(), "a project named like her");
        Ok(())
    })
    .await
    .unwrap();
    // Old names still read as hers.
    let names = s.db.run(async move |c| crate::people::Names::load(c, Some(admin)).await).await.unwrap();
    assert!(names.is_person("mira") && names.is_person("mira-k"));
}

/// A token can't be named like a person: its writes would read as theirs (the second review).
/// And nobody takes the name of a machine's or the consultant's token.
#[tokio::test]
async fn a_token_cant_take_a_persons_name() {
    let s = TestServer::start().await;
    let admin = s.admin().await;
    s.db.run(async move |c| {
        use crate::approvals::create;
        let asked =
            create(c, "token_create", &json!({"kind": "admin", "name": "Giosuel"}), "viber@pc", "pc", None).await;
        assert!(asked.is_err(), "an admin token named like the admin was accepted for approval");
        assert!(create(c, "connect", &json!({}), "giosuel", "", None).await.is_err(), "a machine named like them");
        assert!(auth::create_token(c, TokenKind::Admin, "GIOSUEL", None).await.is_err());
        assert!(auth::create_token(c, TokenKind::Device, "giosuel", None).await.is_err());
        // The other way round.
        auth::create_token(c, TokenKind::Admin, "helper", None).await?;
        let x = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()).await?;
        let e = crate::people::set_profile(c, x, "Helper", "x@x.org", "fox").await.expect_err("a token's name");
        assert!(format!("{e:#}").contains("is a token's name"), "{e:#}");
        // A builder writes under its name too, either way round.
        assert!(auth::create_token(c, TokenKind::Builder, "giosuel", None).await.is_err(), "a builder named like them");
        auth::create_token(c, TokenKind::Builder, "hq", None).await?;
        assert!(crate::people::set_profile(c, x, "hq", "x@x.org", "fox").await.is_err(), "a builder's name");
        // A revoked token's name stays on what it wrote: it isn't free for a person either.
        q!("UPDATE tokens SET revoked_at = 1").exec(c).await?;
        assert!(crate::people::set_profile(c, x, "helper", "x@x.org", "fox").await.is_err(), "a revoked token's name");
        assert!(crate::people::set_profile(c, x, "hq", "x@x.org", "fox").await.is_err(), "a revoked builder's name");
        Ok(())
    })
    .await
    .unwrap();
}

/// Someone whose name is a token's or a project's already (from before names were checked) still
/// changes their icon and email (the review of the fix): only a change of name is refused.
#[tokio::test]
async fn a_name_that_clashes_already_keeps_its_profile() {
    let s = TestServer::start().await;
    let (_, mira) = two_people(&s).await;
    s.db.run(async move |c| {
        use crate::people::{get, set_profile};
        auth::create_token(c, TokenKind::Device, "mira@laptop", None).await?;
        q!("UPDATE tokens SET name = 'mira'").exec(c).await?;
        q!("INSERT INTO projects (slug, name, created_at) VALUES ('mira', 'Mira', 0)").exec(c).await?;
        set_profile(c, mira, "mira", "mira@x.org", "owl").await?;
        let p = get(c, mira).await?.unwrap();
        assert_eq!((p.email.as_str(), p.icon.as_str()), ("mira@x.org", "owl"));
        // A new name is checked as ever, and the old one isn't hers to come back to.
        auth::create_token(c, TokenKind::Admin, "helper", None).await?;
        assert!(set_profile(c, mira, "helper", "mira@x.org", "owl").await.is_err(), "a token's name");
        set_profile(c, mira, "mira-k", "mira@x.org", "owl").await?;
        assert!(set_profile(c, mira, "mira", "mira@x.org", "owl").await.is_err(), "back to a token's name");
        Ok(())
    })
    .await
    .unwrap();
}

/// A link made on the server for someone (`flow server setup` again, `add-device`) can't be
/// withdrawn from their browsers (the second review): it's for when one is in other hands.
#[tokio::test]
async fn links_made_on_the_server_arent_withdrawn_in_the_browser() {
    let s = TestServer::start().await;
    let (admin, mira) = two_people(&s).await;
    let rows =
        s.db.run(async move |c| {
            use crate::auth::create_login_link;
            use crate::auth::{LINK_MINUTES, purpose};
            create_login_link(c, purpose::SETUP, Some(admin), None, LINK_MINUTES).await?;
            let setup = q!("SELECT max(rowid) FROM login_links").one::<i64>(c).await?;
            create_login_link(c, purpose::DEVICE, Some(admin), None, LINK_MINUTES).await?;
            let device = q!("SELECT max(rowid) FROM login_links").one::<i64>(c).await?;
            // One the admin made for mira in Settings: hers to withdraw.
            create_login_link(c, purpose::DEVICE, Some(mira), Some(admin), LINK_MINUTES).await?;
            let mine = q!("SELECT max(rowid) FROM login_links").one::<i64>(c).await?;
            Ok((setup, device, mine))
        })
        .await
        .unwrap();
    let withdraw = |id: i64, cookie: String| {
        let s = &s;
        async move {
            let res = s.http.post(s.url(&format!("/settings/links/{id}/withdraw"))).header(COOKIE, &cookie);
            res.header(ORIGIN, &s.base).send().await.unwrap().status()
        }
    };
    let admin_cookie = s.cookie_for(admin).await;
    assert_eq!(withdraw(rows.0, admin_cookie.clone()).await, StatusCode::NOT_FOUND, "the setup-again link");
    assert_eq!(withdraw(rows.1, admin_cookie).await, StatusCode::NOT_FOUND, "the server's device link");
    assert_eq!(withdraw(rows.2, s.cookie_for(mira).await).await, StatusCode::SEE_OTHER, "the admin's link for her");
}
