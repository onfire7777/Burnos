//! Only loopback fixtures with synthetic credentials. No remote accounts.
use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{atomic::AtomicBool, mpsc},
    thread,
};

pub(crate) const FAKE: &str = "fictional-no-account-12345";

pub(crate) fn flag() -> Cancel {
    Arc::new(AtomicBool::new(false))
}

pub(crate) fn read(socket: &mut TcpStream) -> (String, Vec<u8>) {
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut head).unwrap() > 0);
        assert!(head.len() < 16000);
    }
    let size = head
        .lines()
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
        })
        .map(|(_, n)| n.trim().parse::<usize>().unwrap())
        .unwrap_or_default();
    assert!(size < 100_000);
    let mut body = vec![0; size];
    reader.read_exact(&mut body).unwrap();
    (head, body)
}

pub(crate) fn fixture(
    provider: Provider,
    mut handler: impl FnMut(TcpStream) + Send + 'static,
    n: usize,
) -> (Connection, thread::JoinHandle<()>) {
    let s = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = Connection::new(provider, Secret::parse(FAKE.as_bytes().to_vec()).unwrap());
    c.test_port = Some(s.local_addr().unwrap().port());
    s.set_nonblocking(true).unwrap();
    let t = thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(10);
        let mut left = n;
        while left > 0 {
            if let Ok((socket, _)) = s.accept() {
                // BSD sockets can inherit O_NONBLOCK from the listener.
                socket.set_nonblocking(false).unwrap();
                handler(socket);
                left -= 1;
            } else {
                assert!(Instant::now() < end, "Missing local HTTP request");
                thread::sleep(Duration::from_millis(5));
            }
        }
    });
    (c, t)
}

pub(crate) fn reply(socket: &mut TcpStream, body: &str, mime: &str) {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(header.as_bytes()).unwrap();
    for b in body.as_bytes().chunks(3) {
        socket.write_all(b).unwrap();
    }
}

pub(crate) fn completion(text: &str) -> String {
    let event = json!({"type":"response.completed","response":{"status":"completed","error":null,"output":[
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}]}});
    format!("event: response.completed\r\ndata: {event}\r\n\r\n")
}
pub(crate) fn delta(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"type":"response.output_text.delta","delta":text})
    )
}

#[test]
fn accepts_utf8_across_each_byte_and_requires_matching_completion() -> Result<()> {
    let phrase = "It’s café time. What next?";
    let event = format!(
        ": keepalive\n\n{}{}data: [DONE]\n\n",
        delta(phrase),
        completion(phrase)
    );
    for split in 1..=event.len() {
        let mut s = protocol::Events::default();
        let mut prefixes = vec![];
        for b in event.as_bytes().chunks(split) {
            s.feed(b, &mut |s| prefixes.push(s.to_owned()))?;
        }
        assert_eq!(s.finish()?, (phrase.to_owned(), None));
        assert_eq!(prefixes, [phrase]);
    }
    for raw in [
        delta("interrupted"),format!("{}{}",delta("a"),completion("b")),
        "data: [DONE]\n\n".into(),
        "data: {\"type\":\"error\",\"message\":\"never echo this\"}\n\n".into(),
        "data: {\"type\":\"response.incomplete\"}\n\n".into(),
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"function_call\"}]}}\n\n".into(),
        completion("my api key is fictional"),
        "data: ".repeat(50_000), delta(&"x".repeat(17_000))
    ]{
        let mut s=protocol::Events::default();
        let err=s.feed(raw.as_bytes(),&mut |_|{}).and_then(|_|s.finish()).unwrap_err();
        assert!(!err.to_string().contains("never echo"));
    }
    Ok(())
}

#[test]
fn fixed_origin_and_safe_model_parameters() {
    for key in [
        "",
        "too-short",
        "abcdefghijk\nHost: unexpected",
        "fictional provider key",
        "🔑fictional-key",
    ] {
        assert!(Secret::parse(key.as_bytes().to_vec()).is_err());
    }
    for id in [
        "",
        "../bad",
        "my model",
        "gpt-\ninjected",
        "api/../../other",
    ] {
        assert!(protocol::message(id, "instructions", &[], "test", false).is_err());
    }
    let list = json!({"data":[{"id":"gpt-fake"},{"id":"gpt-fake"},{"id":"gpt-audio"},{"id":"bogus"},{"id":"gpt-mini"},{"id":"gpt-test\nfoo"}]});
    assert_eq!(
        protocol::catalog(Provider::OpenAI, &list).unwrap(),
        ["gpt-mini", "gpt-fake"]
    );
    let list = json!({"data":[{"id":"maker/choice:free"},{"id":"not/text","architecture":{"output_modalities":["image"]}}]});
    assert_eq!(
        protocol::catalog(Provider::OpenRouter, &list).unwrap(),
        ["maker/choice:free"]
    );
}

#[test]
fn os_client_streams_to_completion_and_disables_storage() -> Result<()> {
    let words = "Lights are on. Ready?";
    let (connection, t) = fixture(
        Provider::OpenAI,
        move |mut socket| {
            let (headers, bytes) = read(&mut socket);
            assert!(headers.starts_with("POST /v1/responses "));
            let text = headers.to_ascii_lowercase();
            assert!(text.contains(&format!("authorization: bearer {FAKE}\r\n")));
            assert!(!text.contains("cookie:"));
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["store"], false);
            assert_eq!(v["stream"], true);
            assert_eq!(v["model"], "gpt-example");
            assert_eq!(v["input"], json!([{"role":"user","content":"What is on?"}]));
            assert!(v.get("tools").is_none());
            reply(
                &mut socket,
                &format!(
                    "{}{}{}",
                    delta("Lights are on. "),
                    delta("Ready?"),
                    completion(words)
                ),
                "text/event-stream",
            );
        },
        1,
    );
    let route = Route {
        connection,
        model: "gpt-example".into(),
        grant: 1,
    };
    let mut partial = vec![];
    let got = route.answer("test", &[], "What is on?", false, &flag(), |s| {
        partial.push(s.to_owned())
    })?;
    t.join().unwrap();
    assert_eq!(got, (words.to_owned(), None));
    assert_eq!(partial, ["Lights are on. ", words]);
    Ok(())
}

#[test]
fn refuse_redirect_before_sending_authorization_elsewhere() {
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let port = other.local_addr().unwrap().port();
    let (c, t) = fixture(
        Provider::OpenAI,
        move |mut socket| {
            let (headers, _) = read(&mut socket);
            assert!(headers.starts_with("GET /v1/models "));
            let response = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{port}/different\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).unwrap()
        },
        1,
    );
    let err = c.catalog(&flag()).unwrap_err().to_string();
    assert!(err.contains("redirect"), "{err}");
    t.join().unwrap();
    assert!(other.accept().is_err());
}

#[test]
fn verify_openrouter_key_before_listing_and_drop_cookies() -> Result<()> {
    let mut first = true;
    let (c, t) = fixture(
        Provider::OpenRouter,
        move |mut socket| {
            let (headers, _) = read(&mut socket);
            if first {
                first = false;
                assert!(headers.starts_with("GET /api/v1/key "));
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: tracker=fictional\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":{}}";
                socket.write_all(resp.as_bytes()).unwrap()
            } else {
                assert!(headers.starts_with("GET /api/v1/models "));
                assert!(!headers.to_lowercase().contains("cookie:"));
                reply(
                    &mut socket,
                    r#"{"data":[{"id":"test/model"}]}"#,
                    "application/json",
                );
            }
        },
        2,
    );
    assert_eq!(c.catalog(&flag())?, ["test/model"]);
    t.join().unwrap();
    Ok(())
}

#[test]
fn cancellation_does_not_wait_for_a_stalled_service() {
    let (waiting, ready) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    let (c, t) = fixture(
        Provider::OpenAI,
        move |mut socket| {
            let _ = read(&mut socket);
            waiting.send(()).unwrap();
            let _ = finish.recv_timeout(Duration::from_secs(3));
        },
        1,
    );
    let cancel = flag();
    let stop = cancel.clone();
    let worker = thread::spawn(move || c.catalog(&cancel));
    ready.recv_timeout(Duration::from_secs(6)).unwrap();
    let start = Instant::now();
    stop.store(true, Ordering::Release);
    assert!(worker.join().unwrap().is_err());
    assert!(start.elapsed() < Duration::from_millis(500));
    let _ = release.send(());
    t.join().unwrap();
}

#[test]
fn reflected_credentials_never_become_choices_previews_or_speech() {
    let (c, t) = fixture(
        Provider::OpenAI,
        |mut socket| {
            let (head, _) = read(&mut socket);
            if head.starts_with("GET ") {
                reply(
                    &mut socket,
                    &json!({"data":[{"id":format!("gpt-{FAKE}")}]}).to_string(),
                    "application/json",
                );
            } else {
                let text = format!("Here's a test. {FAKE}.");
                reply(
                    &mut socket,
                    &format!("{}{}", delta(&text), completion(&text)),
                    "text/event-stream",
                );
            }
        },
        2,
    );
    assert!(c.catalog(&flag()).is_err());
    let route = Route {
        connection: c,
        model: "gpt-sample".into(),
        grant: 1,
    };
    let mut prefix = String::new();
    let err = route
        .answer("test", &[], "What comes next?", false, &flag(), |s| {
            prefix.push_str(s)
        })
        .unwrap_err();
    assert!(prefix.is_empty());
    assert!(!err.to_string().contains(FAKE));
    t.join().unwrap();
}

#[test]
fn provider_ignores_superseded_credentials_and_agent_history() {
    let past = |text: &str, superseded| crate::store::Dialogue {
        request: text.into(),
        answer: "ok".into(),
        superseded,
        ..Default::default()
    };
    let turns = [
        past("permitted", false),
        past("withdrawn", true),
        past("bearer fictional", false),
    ];
    for agent in [false, true] {
        let body = protocol::message("gpt-example", "system", &turns, "hello", agent).unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert_eq!(text.contains("permitted"), !agent);
        assert!(!text.contains("withdrawn") && !text.contains("fictional"));
    }
}
