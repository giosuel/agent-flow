//! External APIs (D-339, D-340): calls passed on to a made-up service, and the owner's pages.

use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::Request;

use super::*;

const KEY: &str = "svc-secret-0123456789";

/// What the service got: "METHOD path?query", its headers, its body.
type Seen = Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>;

/// A service on a port of its own that answers by path.
async fn service() -> (String, Seen) {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let app = Router::new().fallback(async move |req: Request| {
        let (p, body) = req.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let what = format!("{} {}", p.method, p.uri);
        s.lock().unwrap().push((what, p.headers.clone(), body.clone()));
        let key = p.headers.get("xi-api-key").map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
        let res = Response::builder();
        match p.uri.path() {
            "/v1/user" => res
                .header("content-type", "application/json")
                .header("x-your-key", &key)
                .header("set-cookie", "a=b")
                .header("x-request-id", "r1")
                .body(Body::from(json!({"xi_api_key": key, "tier": "free"}).to_string())),
            "/v1/speech" => {
                let parts = (0..5u8).map(|i| Ok::<_, std::io::Error>(Bytes::from(vec![i; 1000])));
                res.header("content-type", "audio/mpeg").body(Body::from_stream(futures::stream::iter(parts)))
            }
            "/v1/moved" => res.status(302).header("location", "http://127.0.0.1:1/elsewhere").body(Body::empty()),
            "/v1/denied" => res.status(401).body(Body::from("no")),
            "/v1/broken" => {
                // Its beginning is on the way before it breaks off.
                let parts = futures::stream::unfold(0, async |i| match i {
                    0 => Some((Ok(Bytes::from("half")), 1)),
                    1 => {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        Some((Err(std::io::Error::other("gone")), 2))
                    }
                    _ => None,
                });
                res.body(Body::from_stream(parts))
            }
            _ => res.body(Body::from(body)),
        }
        .unwrap()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen)
}

/// The owner at the pages.
struct Owner<'a> {
    s: &'a TestServer,
    cookie: String,
}

impl Owner<'_> {
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> (StatusCode, String, String) {
        let res = (self.s.http.post(self.s.url(path)).header(COOKIE, &self.cookie).header(ORIGIN, &self.s.base))
            .form(form)
            .send()
            .await
            .unwrap();
        let to = res.headers().get(LOCATION).map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
        (res.status(), to, res.text().await.unwrap())
    }

    async fn page(&self, path: &str) -> String {
        let res = self.s.http.get(self.s.url(path)).header(COOKIE, &self.cookie).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        res.text().await.unwrap()
    }

    async fn add(&self, name: &str, base: &str, key_in: &str, key_name: &str) {
        let (st, to, body) = self
            .post(
                "/settings/apis",
                &[
                    ("name", name),
                    ("title", ""),
                    ("base_url", base),
                    ("key_in", key_in),
                    ("key_name", key_name),
                    ("key", KEY),
                    ("rules", "Narration & effects. Ask me first."),
                ],
            )
            .await;
        assert_eq!((st, to), (StatusCode::SEE_OTHER, format!("/settings?s=apis&as=added&api={name}")), "{body}");
    }
}

/// The Log's rows of calls, oldest first, once there are `n`: a call is logged when it's over.
async fn calls(s: &TestServer, n: usize) -> Vec<(String, String, Option<i64>, Value)> {
    for _ in 0..200 {
        let rows: Vec<(String, String, Option<i64>, Value)> =
            s.db.run(async |c| {
                q!("SELECT summary, severity, status, detail FROM log WHERE via = 'external' ORDER BY seq")
                    .rows(c)
                    .await?
                    .iter()
                    .map(|r| {
                        let d: Value = serde_json::from_str(&r.get::<String>(3)?)?;
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, d["external"].clone()))
                    })
                    .collect()
            })
            .await
            .unwrap();
        if rows.len() >= n {
            assert_eq!(rows.len(), n, "{rows:?}");
            return rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("fewer than {n} calls in the Log");
}

async fn allow(s: &TestServer, project: &str, apis: &[&str]) {
    let (p, a) = (project.to_owned(), apis.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
    s.db.run(async move |c| {
        let id = crate::projects::require(c, &p).await?.id;
        crate::extapis::set_for_project(c, id, &a).await
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_call_is_passed_on_with_the_key_and_never_shows_it() {
    let s = TestServer::start().await;
    let (base, seen) = service().await;
    let token = s.token(TokenKind::Project, Some("ideas")).await;
    let owner = Owner { s: &s, cookie: s.owner_cookie().await };
    owner.add("eleven", &base, "header", "xi-api-key").await;
    allow(&s, "ideas", &["eleven"]).await;

    let res = (s.http.post(s.url("/ext/eleven/v1/echo/a%20b?x=1&y=%2F")).bearer_auth(&token))
        .header("cookie", "af_session_1=zzz")
        .header("x-forwarded-for", "1.2.3.4")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({"text": "Hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.text().await.unwrap(), r#"{"text":"Hello"}"#);
    {
        let seen = seen.lock().unwrap();
        let (what, h, body) = &seen[0];
        assert_eq!(what, "POST /v1/echo/a%20b?x=1&y=%2F", "as it was sent");
        assert_eq!(&body[..], br#"{"text":"Hello"}"#);
        assert_eq!(h["xi-api-key"], KEY);
        assert_eq!(h["anthropic-version"], "2023-06-01");
        assert_eq!(h["content-type"], "application/json");
        assert_eq!(h["host"], base.strip_prefix("http://").unwrap());
        for gone in ["authorization", "cookie", "x-forwarded-for"] {
            assert!(!h.contains_key(gone), "{gone}");
        }
    }

    // A service that returns the key: covered, the same length, and no cookie for our address.
    // The token may come where the service's own library puts a key.
    let res = s.http.get(s.url("/ext/eleven/v1/user")).header("xi-api-key", &token).send().await.unwrap();
    let h = res.headers().clone();
    assert!(!h.contains_key(SET_COOKIE) && !h.contains_key("x-your-key"), "{h:?}");
    assert_eq!(h["x-request-id"], "r1");
    let text = res.text().await.unwrap();
    assert!(!text.contains(KEY) && text.contains(&"*".repeat(KEY.len())) && text.contains("free"), "{text}");
    assert_eq!(h["content-length"], text.len().to_string().as_str());
    assert_eq!(seen.lock().unwrap()[1].1["xi-api-key"], KEY, "the token isn't passed on in its place");

    // Audio in pieces, as it was.
    let res = s.http.get(s.url("/ext/eleven/v1/speech")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.headers()["content-type"], "audio/mpeg");
    let audio = res.bytes().await.unwrap();
    assert_eq!((audio.len(), audio[0], audio[4999]), (5000, 0, 4));

    // A redirect goes back to the agent; the key never follows it.
    let res = s.http.get(s.url("/ext/eleven/v1/moved")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(
        (res.status().as_u16(), &res.headers()[LOCATION]),
        (302, &"http://127.0.0.1:1/elsewhere".parse().unwrap())
    );

    // An answer that breaks off breaks off for the agent too, and the Log says so.
    let res = s.http.get(s.url("/ext/eleven/v1/broken")).bearer_auth(&token).send().await.unwrap();
    assert!(res.bytes().await.is_err());

    // Without a body: whole, too.
    assert_eq!(s.http.head(s.url("/ext/eleven/v1/voices")).bearer_auth(&token).send().await.unwrap().status(), 200);

    let log = calls(&s, 6).await;
    assert!(log.iter().any(|l| l.0 == "Eleven: HEAD voices, 200" && l.3["error"].is_null()), "{log:?}");
    assert_eq!(log.iter().filter(|l| l.0.contains("cut off")).count(), 1, "{log:?}");
    assert_eq!(log[0].0, "Eleven: POST echo/a%20b, 200");
    let d = &log[0].3;
    assert_eq!(
        (&d["sent"], &d["sent_kind"], &d["answer"], &d["today"]),
        (&json!(16), &json!("JSON"), &json!(16), &json!(1))
    );
    assert!(log.iter().any(|l| l.0 == "Eleven: GET speech, 200" && l.3["answer"] == 5000), "{log:?}");
    let broken = log.iter().find(|l| l.0.contains("broken")).unwrap();
    assert!(broken.0.ends_with("200, cut off") && broken.1 == "warn", "{broken:?}");
    // Neither what was sent, nor the query, the key or the token is anywhere in the Log.
    let all: String = s
        .db
        .run(async |c| Ok(q!("SELECT summary || coalesce(detail, '') FROM log").col::<String>(c).await?.join("\n")))
        .await
        .unwrap();
    for secret in [KEY, token.as_str(), "Hello", "%2F"] {
        assert!(!all.contains(secret), "{secret} in the Log");
    }

    // The Log's page: the category, the service as a link, what was called.
    let html = owner.page("/log?q=cat:external").await;
    for part in [
        "External APIs</span>",
        r#"href="/settings?s=apis&#38;api=eleven""#,
        "Open Eleven in Settings",
        "Filter by Eleven",
        "<p class=\"label\">The call</p>",
        "16 B of JSON",
        "JSON, 5",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
}

#[tokio::test]
async fn calls_agentflow_refuses_never_reach_the_service() {
    let s = TestServer::start().await;
    let (base, seen) = service().await;
    let token = s.token(TokenKind::Project, Some("ideas")).await;
    let owner = Owner { s: &s, cookie: s.owner_cookie().await };
    owner.add("eleven", &base, "bearer", "").await;
    owner.add("other", &base, "query", "token").await;
    allow(&s, "ideas", &["eleven"]).await;
    let get = async |token: &str, path: &str| {
        let res = s.http.get(s.url(path)).bearer_auth(token).send().await.unwrap();
        let (st, own) = (res.status().as_u16(), res.headers().contains_key("x-agentflow-refused"));
        (st, own, res.text().await.unwrap())
    };

    let (st, own, body) = get(&token, "/ext/other/v1/voices").await;
    assert!(st == 403 && own && body.contains("ideas may not use Other") && body.contains("ask_for_api"), "{body}");
    let (st, own, body) = get(&token, "/ext/nowhere/v1").await;
    assert!(st == 404 && own && body.contains("may use: eleven"), "{body}");
    // Only a project's agent: not a machine, the consultant or a browser, and not without a token.
    for kind in [TokenKind::Device, TokenKind::Admin, TokenKind::Builder] {
        assert_eq!(get(&s.token(kind, None).await, "/ext/eleven/v1/voices").await.0, 403, "{kind:?}");
    }
    assert_eq!(get("af_prj_wrong", "/ext/eleven/v1/voices").await.0, 401);
    let browser = s.http.get(s.url("/ext/eleven/v1/voices")).header(COOKIE, &owner.cookie).header(ACCEPT, "text/html");
    assert_eq!(browser.send().await.unwrap().status(), StatusCode::FORBIDDEN);

    // Allowed paths and the day's limit.
    let (st, to, _) =
        owner.post("/settings/apis/eleven/limits", &[("daily", "2"), ("paths", "/v1/voices\n/v1/speech/*")]).await;
    assert_eq!((st, to.as_str()), (StatusCode::SEE_OTHER, "/settings?s=apis&as=limits&api=eleven"));
    for bad in ["/ext/eleven/v1/user", "/ext/eleven/v1/speech/..%2fuser", "/ext/eleven", "/ext/eleven/v1/voices/"] {
        let (st, own, body) = get(&token, bad).await;
        assert!(st == 403 && own && body.contains("Allowed: /v1/voices"), "{bad}: {st} {body}");
    }
    assert!(seen.lock().unwrap().is_empty(), "nothing was sent so far");
    assert_eq!(get(&token, "/ext/eleven/v1/voices?n=1").await.0, 200);
    assert_eq!(get(&token, "/ext/eleven/v1/speech/x").await.0, 200);
    let (st, own, body) = get(&token, "/ext/eleven/v1/voices").await;
    assert!(st == 429 && own && body.contains("2 calls a day"), "{body}");
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(seen.lock().unwrap()[0].1["authorization"], format!("Bearer {KEY}").as_str());

    // A key in the address: in no answer, and not in the Log when the service can't be reached.
    allow(&s, "ideas", &["eleven", "other"]).await;
    assert_eq!(get(&token, "/ext/other/v1/voices?token=mine&q=a").await.0, 200);
    assert_eq!(seen.lock().unwrap()[2].0, format!("GET /v1/voices?q=a&token={KEY}"));
    owner
        .post(
            "/settings/apis/other/edit",
            &[("title", "Other"), ("base_url", "http://127.0.0.1:1"), ("key_in", "query"), ("key_name", "token")],
        )
        .await;
    let (st, own, body) = get(&token, "/ext/other/v1/voices").await;
    assert!(st == 502 && own && body.contains("can't be reached") && !body.contains(KEY), "{body}");

    let html = owner.page("/log?q=cat:external").await;
    assert!(
        html.contains("Refused: ideas may make 2 calls a day to Eleven") && html.contains("2 of 2 calls"),
        "{html}"
    );
    assert!(!html.contains(KEY));
}

#[tokio::test]
async fn the_owner_registers_services_and_answers_requests() {
    let s = TestServer::start().await;
    let (base, _) = service().await;
    let token = s.token(TokenKind::Project, Some("ideas")).await;
    let owner = Owner { s: &s, cookie: s.owner_cookie().await };
    let api = async |method: reqwest::Method, path: &str, body: Value| {
        let res = s.http.request(method, s.url(path)).bearer_auth(&token).json(&body).send().await.unwrap();
        (res.status().as_u16(), res.json::<Value>().await.unwrap())
    };
    let (get, post) = (reqwest::Method::GET, reqwest::Method::POST);
    assert_eq!(api(get.clone(), "/api/external-apis", Value::Null).await, (200, Value::Null));

    // A refused form keeps what was typed, never the key.
    let typed = [
        ("name", "eleven"),
        ("title", "ElevenLabs"),
        ("base_url", "http://api.elevenlabs.io"),
        ("key_in", "header"),
        ("key_name", "xi-api-key"),
        ("key", KEY),
        ("rules", "Ask <me> first."),
    ];
    let (st, _, html) = owner.post("/settings/apis", &typed).await;
    assert_eq!(st, StatusCode::OK);
    for part in ["The address starts with https://", r#"value="http://api.elevenlabs.io""#, "Ask &#60;me&#62; first."] {
        assert!(html.contains(part), "{part}: {html}");
    }
    assert!(!html.contains(KEY));
    owner.add("eleven", &base, "header", "xi-api-key").await;
    let html = owner.page("/settings?s=apis&as=added&api=eleven").await;
    assert!(html.contains("Added. Now tick it") && html.contains(r#"id="api-eleven" open"#), "{html}");
    assert!(html.contains("Narration &#38; effects</span>") && html.contains("No project may use it yet."), "{html}");
    assert!(!html.contains(KEY));

    // An agent asks; the owner sees who and why, and allows it; the agent hears of it.
    let (st, v) = api(get.clone(), "/api/external-apis", Value::Null).await;
    assert!(st == 200 && v["yours"] == json!([]) && v["others"][0]["name"] == "eleven", "{v}");
    let ask = json!({"reason": "Narration for the first video"});
    assert_eq!(api(post.clone(), "/api/external-apis/nowhere/ask", ask.clone()).await.0, 400);
    assert_eq!(api(post.clone(), "/api/external-apis/eleven/ask", json!({"reason": " "})).await.0, 400);
    assert_eq!(api(post.clone(), "/api/external-apis/eleven/ask", ask.clone()).await.0, 200);
    let html = owner.page("/settings?s=apis").await;
    for part in ["<b>ideas</b> asks to use Eleven: “Narration for the first video”", "1 asks</span>"] {
        assert!(html.contains(part), "{part}: {html}");
    }
    let pid = s.db.run(async |c| Ok(crate::projects::require(c, "ideas").await?.id)).await.unwrap().to_string();
    let form = [("project", pid.as_str())];
    let to = async |what: &str| owner.post(&format!("/settings/apis/eleven/{what}"), &form).await.1;
    assert_eq!(to("allow").await, "/settings?s=apis&as=allow&api=eleven");
    assert_eq!(to("deny").await, "/settings?s=apis&as=gone&api=eleven", "answered once");
    let (_, v) = api(get.clone(), "/api/external-apis", Value::Null).await;
    assert_eq!(v["yours"][0]["call"], format!("{}/ext/eleven", s.base), "{v}");
    assert_eq!(v["yours"][0]["rules"], "Narration & effects. Ask me first.");
    let (_, news) = api(get.clone(), "/api/news", Value::Null).await;
    assert!(news.to_string().contains("You may use Eleven now"), "{news}");
    assert_eq!(api(post.clone(), "/api/external-apis/eleven/ask", ask).await.0, 400, "it may already");

    // A 401 marks the key until a new one is in.
    let call = async |path: &str| s.http.get(s.url(path)).bearer_auth(&token).send().await.unwrap().status().as_u16();
    assert_eq!(call("/ext/eleven/v1/denied").await, 401);
    assert!(owner.page("/settings?s=apis").await.contains(r#"<span class="chip warn">key refused</span>"#));
    assert_eq!(owner.post("/settings/apis/eleven/key", &[("key", "a-new-key-1234")]).await.0, StatusCode::SEE_OTHER);
    assert!(!owner.page("/settings?s=apis").await.contains("key refused"));

    // The project's Settings: checked, then not; its agent hears of that too.
    let html = owner.page("/p/ideas/settings").await;
    assert!(html.contains(r#"name="apis" value="eleven" checked"#), "{html}");
    assert_eq!(owner.post("/p/ideas/settings", &[("name", "ideas"), ("apis", "gone")]).await.0, StatusCode::OK);
    let (st, to, _) = owner
        .post(
            "/p/ideas/settings",
            &[
                ("name", "ideas"),
                ("description", ""),
                ("repo", ""),
                ("checkout", ""),
                ("machine", ""),
                ("model", ""),
                ("effort", ""),
                ("ports", ""),
                ("build_product", ""),
            ],
        )
        .await;
    assert_eq!((st, to.as_str()), (StatusCode::SEE_OTHER, "/p/ideas/settings?settings=saved"));
    assert_eq!(call("/ext/eleven/v1/voices").await, 403);
    let (_, news) = api(get.clone(), "/api/news", Value::Null).await;
    assert!(news.to_string().contains("External APIs you may use now: none"), "{news}");

    // Removed: gone with its key; its calls stay in the Log.
    let (st, to, _) = owner.post("/settings/apis/eleven/remove", &[]).await;
    assert_eq!((st, to.as_str()), (StatusCode::SEE_OTHER, "/settings?s=apis&as=remove"));
    let left: i64 = s.db.run(async |c| q!("SELECT count(*) FROM external_apis").one(c).await).await.unwrap();
    assert_eq!(left, 0);
    assert_eq!(calls(&s, 2).await[0].0, "Eleven: GET denied, 401: the key was refused");

    // None of it is for anyone else.
    for path in ["/settings/apis", "/settings/apis/eleven/remove"] {
        let res = s.http.post(s.url(path)).bearer_auth(&token).form(&form).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}");
    }
}
