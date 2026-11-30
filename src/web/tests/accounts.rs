//! People: the admin, invites, devices, profiles and settings.

use super::*;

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
    let admin = s.db.call(|c| crate::people::admin(c)).await.unwrap().unwrap();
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
    let everyone = s.db.call(|c| crate::people::list(c)).await.unwrap();
    assert_eq!(everyone.len(), 2);
    let mira = everyone.iter().find(|p| !p.admin).unwrap().clone();
    assert_eq!(mira.invited_by, Some(admin.id));

    // Only the admin's invites work: one made by someone else is refused and stays unused.
    let forged = s
        .db
        .call(move |c| auth::create_login_link(c, auth::purpose::INVITE, None, Some(mira.id), auth::INVITE_MINUTES))
        .await
        .unwrap();
    let res = s.http.post(s.url(&format!("/invite/{forged}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(s.db.call(|c| crate::people::list(c)).await.unwrap().len(), 2, "nobody new");

    // A device link for someone named signs in as them; an unknown name is refused.
    s.db.call(move |c| Ok(c.execute("UPDATE people SET username = 'mira' WHERE id = ?1", [mira.id])?)).await.unwrap();
    assert!(ask(json!({"request": "add_device", "username": "nobody"})).await.is_err());
    let v = ask(json!({"request": "add_device", "username": "Mira"})).await.unwrap();
    assert_eq!(v["person"], "mira");
    let device = secret(&v);
    let page = s.http.get(s.url(&format!("/device/{device}"))).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Add this device") && page.contains("<strong>mira</strong>"), "{page}");

    // People can't touch each other's browsers.
    let admin_sessions: Vec<i64> =
        s.db.call(move |c| {
            let mut st = c.prepare("SELECT id FROM web_sessions WHERE person_id = ?1")?;
            Ok(st.query_map([admin.id], |r| r.get(0))?.collect::<Result<_, _>>()?)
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
    assert_eq!(s.db.call(|c| crate::people::list(c)).await.unwrap().len(), 2, "still the same admin");

    // An expired link shows that it expired.
    let old =
        s.db.call(move |c| auth::create_login_link(c, auth::purpose::DEVICE, Some(mira.id), None, auth::LINK_MINUTES))
            .await
            .unwrap();
    s.db.call(|c| Ok(c.execute("UPDATE login_links SET expires_at = 0 WHERE used_at IS NULL", [])?)).await.unwrap();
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
    let mira =
        s.db.call(move |c| crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4()))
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
    let p = s.db.call(move |c| crate::people::get(c, mira)).await.unwrap().unwrap();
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
    let me = s.db.call(move |c| crate::people::get(c, admin)).await.unwrap().unwrap();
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
    let id: i64 =
        s.db.call(|c| {
            Ok(c.query_row("SELECT rowid FROM login_links WHERE purpose = 'invite' AND used_at IS NULL", [], |r| {
                r.get(0)
            })?)
        })
        .await
        .unwrap();

    // Someone who isn't the admin sees the people, but can't invite or withdraw the admin's invite.
    let mira =
        s.db.call(move |c| {
            let m = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4())?;
            crate::people::set_profile(c, m, "mira", "m@x.org", "frog")?;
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
    let admin = s.db.call(|c| crate::people::admin(c)).await.unwrap().unwrap().id;
    s.db.call(move |c| crate::people::set_profile(c, admin, "giosuel", "me@giosuel.ch", "owl")).await.unwrap();

    // A setup link made for the first setup doesn't reset the admin made since.
    let stale =
        s.db.call(|c| auth::create_login_link(c, auth::purpose::SETUP, None, None, auth::LINK_MINUTES)).await.unwrap();
    assert_eq!(post(format!("/setup/{stale}"), "").await.status(), StatusCode::BAD_REQUEST);

    // Setting up again voids the admin's own links and push devices.
    let mine = secret(&ask(json!({"request": "add_device"})).await);
    s.db.call(move |c| {
        Ok(c.execute(
            "INSERT INTO push_subscriptions (endpoint, p256dh, auth, device, created_at, person_id) VALUES ('https://web.push.apple.com/x', 'k', 'a', 'd', 0, ?1)",
            [admin],
        )?)
    })
    .await
    .unwrap();
    let again = secret(&ask(json!({"request": "setup", "confirm": "giosuel"})).await);
    assert_eq!(post(format!("/setup/{again}"), "").await.status(), StatusCode::SEE_OTHER);
    assert_eq!(post(format!("/device/{mine}"), "").await.status(), StatusCode::GONE, "the admin's device link went");
    let devices = s.db.call(move |c| crate::push::devices(c, admin)).await.unwrap();
    assert!(devices.is_empty(), "and their devices' notifications");

    // Another site can't post a link for a browser (login CSRF); ours can.
    let link = secret(&ask(json!({"request": "add_device"})).await);
    assert_eq!(post(format!("/device/{link}"), "https://evil.example").await.status(), StatusCode::FORBIDDEN);
    // /login/link takes only sign-in links: a device link is refused there and stays unused.
    assert_eq!(post(format!("/login/link/{link}"), "").await.status(), StatusCode::GONE);
    assert_eq!(post(format!("/device/{link}"), "").await.status(), StatusCode::SEE_OTHER);

    // The admin removes someone: their browser is signed out, they can't come back.
    let mira =
        s.db.call(move |c| {
            let m = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4())?;
            crate::people::set_profile(c, m, "mira", "m@x.org", "frog")?;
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
    assert!(s.db.call(move |c| crate::people::get(c, mira)).await.unwrap().is_none());

    // Names that would pass for someone else.
    let (ok_stand_in, ok_project) =
        s.db.call(move |c| {
            let x = crate::people::create(c, false, Some(admin), webauthn_rs::prelude::Uuid::new_v4())?;
            Ok((
                crate::people::set_profile(c, x, "person-3", "x@x.org", "fox").is_err(),
                crate::projects::create(c, "giosuel", "Giosuel", "owner").is_err(),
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
