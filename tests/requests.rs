//! Broker-mediated HTTP is available only inside one authorized invocation.
mod common;
use common::{TestResult, component};
use dekopon_broker_host::{BrokerHostError, HostCallRejection, PolicyViolation};
use dekopon_provider_sdk::provider::{Header, Response};
use dekopon_provider_sdk_testkit::{Harness, HarnessError, HttpScript, Native};
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};

fn script() -> TestResult<HttpScript> {
    // The deployed crates.io GET use case, served locally by the broker's HTTP fixture.
    Ok(HttpScript::new(
        "crates.io",
        "GET",
        Response {
            status: 200,
            headers: vec![Header::text("content-type", "application/json")?],
            body: br#"{"crate":{"name":"serde","max_version":"1.0.229"}}"#.to_vec(),
        },
    ))
}
fn program(origin: &str) -> Value {
    json!({"script":format!("import dekopon_requests as requests\nr = requests.get({:?})\nimport json; print(json.dumps([r.status_code, r.json()['crate']['name'], r.json()['crate']['max_version']]))", format!("{origin}/api/v1/crates/serde"))})
}
fn result(bytes: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(bytes)
}

#[test]
fn deployed_crates_io_get_uses_authorized_http_in_real_component_and_native() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let path = component().unwrap();
            let run = Harness::<PythonProvider>::get(&path).http(script().unwrap());
            let origin = run.origin().expect("broker HTTPS fixture").to_owned();
            let actual = run
                .call("python.eval", program(&origin))
                .expect("authorized component call");
            assert_eq!(actual.status, 0, "{}", actual.stderr);
            assert_eq!(
                result(&actual.stdout).unwrap(),
                json!([200, "serde", "1.0.229"])
            );
            let native = Native::<PythonProvider>::new().http(script().unwrap());
            let local = native.call("python.eval", &program("https://crates.io").to_string());
            assert_eq!(local.status, 0, "{}", local.stderr);
            assert_eq!(
                result(&local.stdout).unwrap(),
                result(&actual.stdout).unwrap()
            );
            let requests = native.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests[0].uri, "https://crates.io/api/v1/crates/serde");
            assert!(requests[0].body.is_empty());
            assert!(
                requests[0]
                    .headers
                    .iter()
                    .any(|header| header.name == "user-agent"
                        && header.value
                            == format!("dekopon-provider-python/{}", env!("CARGO_PKG_VERSION"))
                                .as_bytes()),
                "public APIs require the fixed User-Agent"
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn broker_denies_without_http_grant_and_next_invocation_remains_isolated() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let native = Native::<PythonProvider>::new().http(script().unwrap());
            let first = native.call("python.eval", &program("https://crates.io").to_string());
            assert_eq!(first.status, 0, "{}", first.stderr);
            assert_eq!(
                result(&first.stdout).unwrap(),
                json!([200, "serde", "1.0.229"])
            );
            // A separate VM cannot reuse the prior invocation's HTTP grant. The new invocation
            // has its own handle, but without a broker grant its request is denied.
            let no_grant = Native::<PythonProvider>::new();
            let denied = no_grant.call("python.eval", &program("https://crates.io").to_string());
            assert_eq!(denied.status, 1);
            assert_eq!(denied.stderr, "RequestException: denied\n");
            // Native records attempted calls *before* checking its fixture; one denied attempt
            // must not be mistaken for a successful network request or reused first fixture.
            assert_eq!(no_grant.requests().len(), 1);
            let real_denial = Harness::<PythonProvider>::get(component().unwrap())
                .call("python.eval", program("https://crates.io"))
                .expect_err("the broker denies HTTP without a grant");
            let HarnessError::Invocation(failure) = real_denial else {
                panic!("expected broker invocation failure: {real_denial:?}");
            };
            assert!(
                matches!(
                    failure.error.as_ref(),
                    BrokerHostError::HostCallRejected {
                        reason: HostCallRejection::Http(PolicyViolation::Denied(_)),
                        ..
                    }
                ),
                "{failure:?}"
            );
            assert!(
                failure.http_calls.is_empty(),
                "no HTTP transport call without grant: {failure:?}"
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn http_grant_is_not_needed_for_pure_scripts_and_import_alone_is_safe() -> TestResult<()> {
    let real = Harness::<PythonProvider>::get(component()?)
        .call(
            "python.eval",
            json!({"script":"import dekopon_requests\nprint(42)"}),
        )
        .expect("pure call");
    assert_eq!(real.status, 0, "{}", real.stderr);
    assert_eq!(result(&real.stdout)?, 42);
    Ok(())
}

fn scripted(
    status: u16,
    body: Vec<u8>,
    headers: Vec<Header>,
) -> TestResult<dekopon_provider_sdk_testkit::Run<PythonProvider>> {
    Ok(
        Harness::<PythonProvider>::get(component()?).http(HttpScript::new(
            "localhost",
            "GET",
            Response {
                status,
                headers,
                body,
            },
        )),
    )
}

fn request_script(origin: &str, body: &str) -> Value {
    json!({"script": format!("import dekopon_requests as requests\nbase = {:?}\n{body}", origin)})
}

#[test]
fn broker_denies_out_of_scope_host_and_method_before_transport() -> TestResult<()> {
    let run = scripted(200, b"ok".to_vec(), vec![])?;
    let mismatched_host = run.call(
        "python.eval",
        request_script(
            "https://elsewhere.invalid",
            "requests.get(base + '/not-granted')",
        ),
    );
    let error = mismatched_host.expect_err("host mismatch must be a fatal broker refusal");
    assert!(
        format!("{error:?}").to_ascii_lowercase().contains("denied"),
        "{error:?}"
    );

    // A GET grant cannot be used for HEAD, even if the Python script catches the exception.
    let run = scripted(200, Vec::new(), vec![])?;
    let origin = run.origin().expect("broker fixture").to_owned();
    let denied = run.call("python.eval", request_script(&origin, "try:\n    requests.head(base + '/index')\nexcept requests.RequestException:\n    pass\nprint('caught')"));
    let error = denied.expect_err("caught method denial remains fatal at the broker");
    assert!(
        format!("{error:?}").to_ascii_lowercase().contains("denied"),
        "{error:?}"
    );
    Ok(())
}

#[test]
fn host_call_budget_survives_guest_exception_handler() -> TestResult<()> {
    let run = scripted(200, b"one".to_vec(), vec![])?;
    let origin = run.origin().expect("broker fixture").to_owned();
    let denied = run.call("python.eval", request_script(&origin,
        "for i in range(3):\n    try: requests.get(base + '/one')\n    except requests.RequestException: pass\nprint('caught')"));
    let error = denied.expect_err("host call budget must remain exhausted");
    let HarnessError::Invocation(failure) = error else {
        panic!("expected a broker refusal, got {error:?}");
    };
    assert!(
        matches!(
            failure.error.as_ref(),
            BrokerHostError::HostCallRejected {
                reason: HostCallRejection::Http(PolicyViolation::HostCallLimit { .. }),
                ..
            }
        ),
        "{failure:?}"
    );
    assert_eq!(failure.http_calls.len(), 1);
    assert_eq!(failure.http_calls[0].method, "GET");
    Ok(())
}

#[test]
fn redirect_is_data_and_not_followed() -> TestResult<()> {
    let location = format!("https://example.test/{}", "x".repeat(4096));
    let run = scripted(302, Vec::new(), vec![Header::text("location", &location)?])?;
    let origin = run.origin().expect("broker fixture").to_owned();
    let output = run.call("python.eval", request_script(&origin,
        "r = requests.get(base + '/redirect')\nprint(r.status_code, r.ok, len(r.content), r.headers['LoCaTiOn'])\nr.raise_for_status()"))?;
    assert_eq!(output.status, 1);
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!("302 False 0 {location}\n")
    );
    assert_eq!(
        output.stderr,
        format!(
            "HTTPError: HTTP status 302: the redirect to {location} was not followed; get that address yourself\n"
        )
    );
    assert_eq!(output.http_calls.len(), 1, "no redirect follow-up");
    Ok(())
}

#[test]
fn head_uses_only_the_granted_method_and_returns_no_body() -> TestResult<()> {
    let run = Harness::<PythonProvider>::get(component()?).http(HttpScript::new(
        "localhost",
        "HEAD",
        Response {
            status: 200,
            headers: vec![Header::text("link", "</next>")?],
            body: vec![],
        },
    ));
    let origin = run.origin().expect("broker fixture").to_owned();
    let output = run
        .call(
            "python.eval",
            request_script(
                &origin,
                "r = requests.head(base + '/index')\nassert r.headers['Link'] == '</next>'\nimport json; print(json.dumps([r.status_code, len(r.content)]))",
            ),
        )
        .expect("broker-authorized HEAD");
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(result(&output.stdout)?, json!([200, 0]));
    assert_eq!(output.http_calls.len(), 1);
    Ok(())
}

#[test]
fn broker_response_ceiling_and_url_credentials_are_refused() -> TestResult<()> {
    let run = scripted(200, vec![b'x'; 70_000], vec![])?;
    let origin = run.origin().expect("broker fixture").to_owned();
    let error = run
        .call(
            "python.eval",
            request_script(&origin, "requests.get(base + '/large')"),
        )
        .expect_err("64 KiB scripted response exceeds testkit's broker ceiling");
    assert!(
        format!("{error:?}")
            .to_ascii_lowercase()
            .contains("response"),
        "{error:?}"
    );
    let run = scripted(200, Vec::new(), vec![])?;
    let origin = run.origin().expect("broker fixture").to_owned();
    let with_userinfo = origin.replacen("https://", "https://user:password@", 1);
    let error = run
        .call(
            "python.eval",
            request_script(&with_userinfo, "requests.get(base + '/index')"),
        )
        .expect_err("URI credentials must not be sent to host transport");
    assert!(
        format!("{error:?}")
            .to_ascii_lowercase()
            .contains("invalid"),
        "{error:?}"
    );
    Ok(())
}

#[test]
fn json_object_keys_keep_document_order() -> TestResult<()> {
    let run = scripted(200, br#"{"b":1,"a":2}"#.to_vec(), vec![])?;
    let origin = run.origin().expect("broker fixture").to_owned();
    let output = run
        .call(
            "python.eval",
            request_script(
                &origin,
                "import json; print(json.dumps(list(requests.get(base + '/o').json())))",
            ),
        )
        .expect("component invocation");
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(result(&output.stdout)?, json!(["b", "a"]));
    Ok(())
}

#[test]
fn invalid_json_and_out_of_range_numbers_keep_facade_errors() -> TestResult<()> {
    for body in [
        b"not JSON".to_vec(),
        b"9007199254740992".to_vec(),
        b"[".repeat(130),
    ] {
        let run = scripted(200, body, vec![])?;
        let origin = run.origin().expect("broker fixture").to_owned();
        let output = run
            .call(
                "python.eval",
                request_script(&origin, "requests.get(base + '/json').json()"),
            )
            .expect("Python JSON error");
        assert_eq!(output.status, 1, "{}", output.stderr);
        assert!(output.stderr.starts_with("JSONDecodeError: "));
    }
    Ok(())
}

#[test]
fn status_errors_url_limits_and_facade_signature_remain_closed() -> TestResult<()> {
    let run = scripted(404, b"missing".to_vec(), vec![])?;
    let origin = run.origin().expect("broker fixture").to_owned();
    let output = run
        .call(
            "python.eval",
            request_script(
                &origin,
                "requests.get(base + '/missing').raise_for_status()",
            ),
        )
        .expect("HTTP status is a Python facade error");
    assert_eq!(output.status, 1);
    assert_eq!(
        output.stderr,
        "HTTPError: HTTP status 404; r.text has the body\n"
    );
    for source in [
        "requests.get('x' * 8193)",
        "requests.get('https://crates.io/', allow_redirects=True)",
        "requests.get(1)",
    ] {
        let output = Harness::<PythonProvider>::get(component()?)
            .call(
                "python.eval",
                json!({"script": format!("import dekopon_requests as requests\n{source}")}),
            )
            .expect("facade refusal needs no host effect");
        assert_eq!(output.status, 1, "{source}: {}", output.stderr);
        assert!(!output.stderr.is_empty());
        assert_eq!(
            output.http_calls.len(),
            0,
            "{source} cannot reach broker HTTP"
        );
    }
    Ok(())
}

#[test]
fn provider_additional_body_ceiling_is_bounded_after_native_host_response() {
    std::thread::Builder::new().stack_size(32 * 1024 * 1024).spawn(|| {
        for (size, allowed) in [(131_072, true), (131_073, false)] {
            let native = Native::<PythonProvider>::new().http(HttpScript::new("example.test", "GET", Response {
                status: 200, headers: vec![], body: vec![b'x'; size],
            }));
            let output = native.call("python.eval", &json!({"script":
                "import dekopon_requests as r\nprint(len(r.get('https://example.test/large').content))"}).to_string());
            if allowed {
                assert_eq!(output.status, 0, "{}", output.stderr);
                assert_eq!(result(&output.stdout).unwrap(), size);
            } else {
                assert_eq!(output.status, 1);
                assert_eq!(output.stderr, "RequestException: response exceeds 131072 bytes; none of it was returned. Ask for a smaller page\n");
            }
            assert_eq!(native.requests().len(), 1);
        }
    }).unwrap().join().unwrap();
}

fn native_response(
    status: u16,
    headers: &[(&str, &str)],
    body: &str,
    script: &str,
) -> TestResult<(String, String)> {
    let response = Response {
        status,
        headers: headers
            .iter()
            .map(|&(name, value)| Header::text(name, value))
            .collect::<Result<_, _>>()?,
        body: body.as_bytes().to_vec(),
    };
    let input = request_script(
        "https://example.test",
        &format!("r = requests.get(base + '/')\n{script}"),
    );
    let (stdout, stderr) = std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            let native = Native::<PythonProvider>::new()
                .clock(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
                .http(HttpScript::new("example.test", "GET", response));
            let output = native.call("python.eval", &input.to_string());
            assert_eq!(native.requests().len(), 1);
            assert_eq!(output.status, 1, "{}", output.stderr);
            (output.stdout, output.stderr)
        })?
        .join()
        .unwrap_or_else(|cause| std::panic::resume_unwind(cause));
    Ok((String::from_utf8(stdout)?, stderr))
}

#[test]
fn headers_join_next_pages_and_ignore_case() -> TestResult<()> {
    let run = scripted(
        200,
        Vec::new(),
        vec![
            Header::text("link", "</2>; rel=next")?,
            Header::text("link", "</9>; rel=last")?,
            Header::text("x-other", "value")?,
        ],
    )?;
    let origin = run.origin().ok_or("missing fixture origin")?.to_owned();
    let output = run.call(
        "python.eval",
        request_script(
            &origin,
            r#"
h = requests.get(base + '/items').headers
assert "LINK" in h and "missing" not in h
assert h.get("missing") is None and h.get("missing", 42) == 42
assert h["Link"] == h.get("lInk") == dict(h.items())["link"]
print(h["Link"], h["X-Other"])
try:
    h["missing"]
except KeyError:
    print("missing")
"#,
        ),
    )?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        b"</2>; rel=next, </9>; rel=last value\nmissing\n"
    );
    Ok(())
}

#[test]
fn status_reasons_and_waits_use_the_invocation_clock() -> TestResult<()> {
    let long = json!({"message": format!("one\ntwo\t{}", "é".repeat(5000)), "error":"ignored"})
        .to_string();
    for (status, headers, body, expected) in [
        (
            429,
            vec![
                ("Retry-After", "60"),
                ("X-RateLimit-Reset", "1700000012"),
                ("X-RateLimit-Remaining", "0"),
            ],
            r#"{"message":"Too many requests."}"#,
            "429: Too many requests. Try again after 60 seconds.".to_owned(),
        ),
        (
            403,
            vec![
                ("X-RateLimit-Reset", "1700000012"),
                ("X-RateLimit-Remaining", "0"),
            ],
            r#"{"error":"Slow down","detail":"ignored"}"#,
            "403: Slow down. Try again after 12 seconds.".into(),
        ),
        (
            503,
            vec![("retry-after", "Tue, 14 Nov 2023 22:13:21 GMT")],
            r#"{"message":{},"detail":"Busy"}"#,
            "503: Busy. Try again after 1 second.".into(),
        ),
        (
            500,
            vec![("x-ratelimit-reset", "1700000012")],
            "<html>error</html>",
            "500; r.text has the body".into(),
        ),
        (
            429,
            vec![
                ("x-ratelimit-reset", "1699999999"),
                ("x-ratelimit-remaining", "0"),
            ],
            "",
            "429. Try again after 0 seconds; r.text has the body".into(),
        ),
        (
            400,
            vec![],
            long.as_str(),
            format!("400: one two {}…", "é".repeat(292)),
        ),
    ] {
        let (stdout, stderr) = native_response(status, &headers, body, "r.raise_for_status()")?;
        assert!(stdout.is_empty());
        assert_eq!(stderr, format!("HTTPError: HTTP status {expected}\n"));
    }
    Ok(())
}

#[test]
fn redirect_addresses_are_whole_even_when_stderr_is_full() -> TestResult<()> {
    let (_, stderr) = native_response(302, &[], "", "r.raise_for_status()")?;
    assert_eq!(
        stderr,
        "HTTPError: HTTP status 302: the redirect was not followed; no Location header was supplied\n"
    );
    for status in [301, 303, 307, 308] {
        let (_, stderr) = native_response(
            status,
            &[("Location", "/a\tb")],
            "",
            "assert not r.ok\nr.raise_for_status()",
        )?;
        assert_eq!(
            stderr,
            format!(
                "HTTPError: HTTP status {status}: the redirect to /a�b was not followed; get that address yourself\n"
            )
        );
    }
    let prefix = "HTTPError: HTTP status 302: the redirect to ";
    let suffix = " was not followed; get that address yourself\n";
    let exact = "x".repeat(65536 - prefix.len() - suffix.len());
    let (_, stderr) = native_response(302, &[("Location", &exact)], "", "r.raise_for_status()")?;
    assert_eq!(stderr, format!("{prefix}{exact}{suffix}"));
    let (_, stderr) = native_response(
        302,
        &[("Location", &exact)],
        "",
        "print('x' * 4194304)\nr.raise_for_status()",
    )?;
    assert_eq!(
        stderr,
        "[stdout truncated at 4194304 bytes; print the rest from another python call]\nHTTPError: HTTP status 302: the redirect was not followed; see r.headers[\"Location\"]\n"
    );

    let location = format!("/{}", "x".repeat(65536));
    let (stdout, stderr) = native_response(
        302,
        &[("Location", &location)],
        "",
        r#"
import sys
sys.stderr.write("y" * 65536)
try:
    r.raise_for_status()
except requests.HTTPError as e:
    assert r.headers["location"] in str(e)
    print(r.headers["location"])
    raise
"#,
    )?;
    assert_eq!(stdout, format!("{location}\n"));
    assert!(stderr.ends_with("[stderr truncated]\nHTTPError: HTTP status 302: the redirect was not followed; see r.headers[\"Location\"]\n"));
    assert!(stderr.len() <= 65536);
    Ok(())
}

#[test]
fn json_refusals_name_the_limit_and_keep_the_body() -> TestResult<()> {
    let (_, stderr) = native_response(502, &[], "<html>", "r.json()")?;
    assert_eq!(
        stderr,
        "JSONDecodeError: the body of this HTTP 502 answer isn't JSON (line 1 column 1); r.text has it\n"
    );
    for (body, cause) in [
        (
            "9007199254740993".to_owned(),
            "integer must be between -9007199254740991 and 9007199254740991",
        ),
        (
            format!("[{}0]", "0,".repeat(9999)),
            "value exceeds maximum node count of 10000",
        ),
        (
            format!("{}0{}", "[".repeat(32), "]".repeat(32)),
            "value exceeds maximum depth of 32",
        ),
    ] {
        let (stdout, stderr) = native_response(
            200,
            &[],
            &body,
            "import json\nif not r.text.startswith('['): print(json.loads(r.text))\nr.json()",
        )?;
        assert_eq!(
            stderr,
            format!("JSONDecodeError: {cause}; try json.loads(r.text)\n")
        );
        if !body.starts_with('[') {
            assert_eq!(stdout, "9007199254740993\n");
        }
    }
    Ok(())
}

#[test]
fn redirect_logins_are_hidden_and_fragments_stay_separate() -> TestResult<()> {
    for (location, expected) in [
        (
            "https://first:second@example.test/new",
            "https://[redacted]@example.test/new",
        ),
        (
            "//first@example.test:8443/path",
            "//[redacted]@example.test:8443/path",
        ),
        (
            "https://first:p@ss@example.test/",
            "https://[redacted]@example.test/",
        ),
        (
            &format!("//first:{}@example.test/new", "x".repeat(66_000)),
            "//[redacted]@example.test/new",
        ),
        (
            "https://example.test/a@b?next=//c@d",
            "https://example.test/a@b?next=//c@d",
        ),
        ("../a@b", "../a@b"),
        ("/left\tright\u{2028}one\u{2029}two", "/left�right�one�two"),
        ("/left\t\tright\u{0085}end", "/left��right�end"),
    ] {
        let (stdout, stderr) = native_response(
            302,
            &[("Location", location)],
            "",
            "print(r.headers['location'])\nr.raise_for_status()",
        )?;
        assert_eq!(stdout, format!("{expected}\n"));
        assert_eq!(
            stderr,
            format!(
                "HTTPError: HTTP status 302: the redirect to {expected} was not followed; get that address yourself\n"
            )
        );
    }
    let (stdout, stderr) = native_response(
        302,
        &[
            ("LOCATION", "/first"),
            ("location", "//a:b@example.test/last"),
        ],
        "",
        "print(dict(r.headers.items())['location'])\nr.raise_for_status()",
    )?;
    assert_eq!(stdout, "/first, //[redacted]@example.test/last\n");
    assert!(stderr.contains(stdout.trim_end()));
    Ok(())
}
