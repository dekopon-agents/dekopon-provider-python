//! Native buffered HTTP facade. Only the broker import supplies transport or authority.
use rustpython_vm::{
    AsObject, PyPayload, PyResult, VirtualMachine,
    builtins::{PyTypeRef, PyUtf8StrRef},
};

use dekopon_provider_sdk::provider::{Header, Http, Request};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Number, Value};
use std::{cell::RefCell, fmt};

thread_local! {
    // Only an authorized invocation installs its sealed HTTP handle; never an ambient host call.
    static INVOCATION_HTTP: RefCell<Option<Http>> = const { RefCell::new(None) };
}

struct ClearHttp;
impl Drop for ClearHttp {
    fn drop(&mut self) {
        INVOCATION_HTTP.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

pub(crate) fn with_http<R>(http: Http, f: impl FnOnce() -> R) -> R {
    INVOCATION_HTTP.with(|slot| {
        assert!(slot.borrow().is_none(), "nested Python HTTP invocation");
        *slot.borrow_mut() = Some(http);
    });
    let _clear = ClearHttp;
    f()
}

const URL_BYTES: usize = 8_192;
const BODY_BYTES: usize = 131_072;

struct ResponseJson(Value);

impl<'de> Deserialize<'de> for ResponseJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PlainJson;
        impl<'de> Visitor<'de> for PlainJson {
            type Value = ResponseJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ResponseJson(Value::Null))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(ResponseJson(Value::Bool(value)))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(ResponseJson(Value::from(value)))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(ResponseJson(Value::from(value)))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Number::from_f64(value)
                    .map(|number| ResponseJson(Value::Number(number)))
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(ResponseJson(Value::String(value.to_owned())))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(ResponseJson(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(ResponseJson(Value::Array(items)))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut object = Map::new();
                while let Some((key, ResponseJson(value))) = map.next_entry()? {
                    object.insert(key, value);
                }
                Ok(ResponseJson(Value::Object(object)))
            }
        }
        // The SDK enables raw_value, but response JSON object keys are always literal.
        deserializer.deserialize_any(PlainJson)
    }
}

#[rustpython_vm::pymodule(name = "dekopon_requests")]
pub(crate) mod requests_module {
    use super::*;

    use crate::exception::{ExceptionClass, exception, immutable_exception_type};
    use rustpython_vm::{
        Py, PyObjectRef, atomic_func,
        builtins::{PyBaseExceptionRef, PyBytesRef, PyModule},
        function::OptionalArg,
        protocol::{PyMappingMethods, PySequenceMethods},
        pyclass,
        types::{AsMapping, AsSequence},
    };

    fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);
        module.set_attr("RequestException", error(vm)?, vm)?;
        module.set_attr("HTTPError", http_error(vm)?, vm)?;
        module.set_attr("JSONDecodeError", json_error(vm)?, vm)?;
        Ok(())
    }

    fn error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        thread_local! { static CLASS: ExceptionClass = const { ExceptionClass::new() }; }
        immutable_exception_type(
            &CLASS,
            vm,
            "dekopon_requests",
            "RequestException",
            vm.ctx.exceptions.exception_type.to_owned(),
        )
    }

    thread_local! { static HTTP_ERROR: ExceptionClass = const { ExceptionClass::new() }; }

    fn http_error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        immutable_exception_type(&HTTP_ERROR, vm, "dekopon_requests", "HTTPError", error(vm)?)
    }

    const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];
    const REDIRECT_END: &str = " was not followed; get that address yourself";

    // Only the native HTTPError with a complete, single-line redirect gets extra room.
    pub(crate) fn is_redirect_error(error: &PyBaseExceptionRef, message: &str) -> bool {
        HTTP_ERROR.with(|cell| cell.get().is_some_and(|class| error.class().is(class)))
            && message.ends_with(REDIRECT_END)
            && REDIRECTS.iter().any(|status| {
                message.starts_with(&format!("HTTP status {status}: the redirect to "))
            })
            && !message.contains(line_break_or_control)
    }

    fn json_error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        thread_local! { static CLASS: ExceptionClass = const { ExceptionClass::new() }; }
        immutable_exception_type(
            &CLASS,
            vm,
            "dekopon_requests",
            "JSONDecodeError",
            error(vm)?,
        )
    }

    #[pyattr]
    #[pyclass(module = "dekopon_requests", name = "Headers")]
    #[derive(Debug, Default, Clone, PyPayload)]
    struct Headers(std::collections::BTreeMap<String, String>);

    impl From<Vec<Header>> for Headers {
        fn from(headers: Vec<Header>) -> Self {
            let mut fields = Self::default();
            for header in headers {
                let mut value = String::from_utf8_lossy(&header.value);
                if header.name.eq_ignore_ascii_case("location") {
                    value = safe_location(&value).into();
                }
                fields
                    .0
                    .entry(header.name.to_ascii_lowercase())
                    .and_modify(|previous| previous.push_str(", "))
                    .or_default()
                    .push_str(&value);
            }
            fields
        }
    }

    #[pyclass(with(AsMapping, AsSequence))]
    impl Headers {
        #[pymethod]
        fn get(
            &self,
            name: PyUtf8StrRef,
            default: OptionalArg<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyObjectRef {
            self.0
                .get(&name.as_str().to_ascii_lowercase())
                .map(|s| vm.ctx.new_str(s.as_str()).into())
                .unwrap_or_else(|| default.unwrap_or_else(|| vm.ctx.none()))
        }

        #[pymethod]
        fn items(&self, vm: &VirtualMachine) -> Vec<PyObjectRef> {
            self.0
                .iter()
                .map(|(k, v)| vm.new_tuple((k.as_str(), v.as_str())).into())
                .collect()
        }
    }

    impl AsMapping for Headers {
        fn as_mapping() -> &'static PyMappingMethods {
            static MAPPING: PyMappingMethods = PyMappingMethods {
                length: atomic_func!(|obj, _| Ok(Headers::mapping_downcast(obj).0.len())),
                subscript: atomic_func!(|obj, key, vm| {
                    let name: &str = key.try_to_value(vm)?;
                    Headers::mapping_downcast(obj)
                        .0
                        .get(&name.to_ascii_lowercase())
                        .map(|s| vm.ctx.new_str(s.as_str()).into())
                        .ok_or_else(|| vm.new_key_error(key.to_owned()))
                }),
                ass_subscript: None,
            };
            &MAPPING
        }
    }

    impl AsSequence for Headers {
        fn as_sequence() -> &'static PySequenceMethods {
            static SEQUENCE: PySequenceMethods = PySequenceMethods {
                contains: atomic_func!(|obj, key, vm| {
                    let name: &str = key.try_to_value(vm)?;
                    Ok(Headers::sequence_downcast(obj)
                        .0
                        .contains_key(&name.to_ascii_lowercase()))
                }),
                ..PySequenceMethods::NOT_IMPLEMENTED
            };
            &SEQUENCE
        }
    }

    fn line_break_or_control(c: char) -> bool {
        c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
    }

    // Inspect each full Location before joining repeated fields or budgeting stderr.
    // Only the authority can contain a login. Leave @ in paths, queries and fragments alone.
    fn safe_location(value: &str) -> String {
        let address = value.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
        let redacted;
        let destination = if let Some((prefix, rest)) = address.split_once("//")
            && (prefix.is_empty() || (prefix.ends_with(':') && !prefix.contains(['/', '?', '#'])))
            && let Some(authority) = rest.split(['/', '?', '#']).next()
            && let Some(at) = authority.rfind('@')
        {
            let start = value.len() - rest.len();
            redacted = format!("{}[redacted]{}", &value[..start], &rest[at..]);
            &redacted
        } else {
            value
        };
        destination.replace(line_break_or_control, "�")
    }

    fn reason(body: &[u8]) -> Option<String> {
        let Ok(ResponseJson(json)) = serde_json::from_slice(body) else {
            return None;
        };
        let field = ["message", "error", "detail"]
            .iter()
            .filter_map(|key| json.get(key)?.as_str())
            .find(|s| !s.trim().is_empty())?;
        let mut line = field.replace(line_break_or_control, " ");
        if let Some((end, _)) = line.char_indices().nth(300) {
            line.truncate(end);
            line.push('…');
        }
        Some(line)
    }

    impl Headers {
        fn wait(&self, vm: &VirtualMachine) -> PyResult<Option<u64>> {
            let mut deadline = None;
            if let Some(value) = self.0.get("retry-after") {
                if let Ok(seconds) = value.trim().parse::<u64>() {
                    return Ok(Some(seconds));
                }
                if let Ok(date) = chrono::DateTime::parse_from_rfc2822(value.trim()) {
                    deadline = Some(date.timestamp());
                }
            }
            if deadline.is_none()
                && self
                    .0
                    .get("x-ratelimit-remaining")
                    .is_some_and(|v| v.trim() == "0")
                && let Some(reset) = self.0.get("x-ratelimit-reset")
                && let Ok(timestamp) = reset.trim().parse::<i64>()
            {
                deadline = Some(timestamp);
            }
            let Some(deadline) = deadline else {
                return Ok(None);
            };
            let now = crate::time::time_module::time(vm)?.floor() as i64;
            Ok(Some(deadline.saturating_sub(now).max(0) as u64))
        }
    }

    #[pyattr]
    #[pyclass(module = "dekopon_requests", name = "Response")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct Response {
        status: u16,
        headers: Headers,
        body: Vec<u8>,
    }

    #[pyclass]
    impl Response {
        #[pygetset]
        const fn status_code(&self) -> u16 {
            self.status
        }

        #[pygetset]
        fn ok(&self) -> bool {
            self.status < 400 && !self.redirect()
        }

        fn redirect(&self) -> bool {
            REDIRECTS.contains(&self.status)
        }

        #[pygetset]
        fn headers(&self) -> Headers {
            self.headers.clone()
        }

        #[pygetset]
        fn content(&self, vm: &VirtualMachine) -> PyBytesRef {
            vm.ctx.new_bytes(self.body.clone())
        }

        #[pygetset]
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }

        #[pymethod]
        fn json(&self, vm: &VirtualMachine) -> PyResult {
            let limit = |reason: &str| {
                exception(
                    vm,
                    json_error(vm),
                    format!("{reason}; try json.loads(r.text)"),
                )
            };
            if self.body.len() > BODY_BYTES {
                return Err(limit(&format!("JSON exceeds {BODY_BYTES} bytes")));
            }
            check_json_limits(&self.body).map_err(|cause| limit(cause.message()))?;
            let ResponseJson(value) = serde_json::from_slice(&self.body)
                .map_err(|cause| exception(vm, json_error(vm), format!(
                    "the body of this HTTP {} answer isn't JSON (line {} column {}); r.text has it",
                    self.status, cause.line(), cause.column()
                )))?;
            let value = crate::value::safe_json_to_py(&value, vm)?;
            crate::value::py_to_safe_json(&value, vm).map_err(|cause| limit(cause.message()))?;
            Ok(value)
        }

        #[pymethod]
        fn raise_for_status(&self, vm: &VirtualMachine) -> PyResult<()> {
            if self.ok() {
                return Ok(());
            }
            let mut message = format!("HTTP status {}", self.status);
            if self.redirect() {
                if let Some(location) = self
                    .headers
                    .0
                    .get("location")
                    .filter(|s| !s.trim().is_empty())
                {
                    message.push_str(&format!(": the redirect to {location}{REDIRECT_END}"));
                } else {
                    message.push_str(
                        ": the redirect was not followed; no Location header was supplied",
                    );
                }
            } else {
                let reason = reason(&self.body);
                if let Some(reason) = &reason {
                    message.push_str(": ");
                    message.push_str(reason);
                }
                if let Some(seconds) = self.headers.wait(vm)? {
                    if !message.ends_with(['.', '!', '?']) {
                        message.push('.');
                    }
                    let unit = if seconds == 1 { "second" } else { "seconds" };
                    message.push_str(&format!(" Try again after {seconds} {unit}"));
                    if reason.is_some() {
                        message.push('.');
                    }
                }
                if reason.is_none() {
                    message.push_str("; r.text has the body");
                }
            }
            Err(exception(vm, http_error(vm), message))
        }
    }

    #[pyfunction]
    fn get(url: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<Response> {
        request("GET", url.as_str(), vm)
    }

    #[pyfunction]
    fn head(url: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<Response> {
        request("HEAD", url.as_str(), vm)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        include!("../tests/fixtures/requests_json_objects.rs");

        #[test]
        fn response_status_bytes_utf8_and_safe_json_are_bounded() {
            std::thread::Builder::new()
                .stack_size(32 * 1024 * 1024)
                .spawn(|| {
                    crate::eval::interpreter().enter(|vm| {
                        let response = Response {
                            headers: Headers::default(),
                            status: 200,
                            body: br#"{"answer":42}"#.to_vec(),
                        };
                        assert_eq!(response.status_code(), 200);
                        assert!(response.ok());
                        assert!(response.raise_for_status(vm).is_ok());
                        let value = response.json(vm).expect("JSON");
                        assert_eq!(
                            crate::value::py_to_safe_json(&value, vm).unwrap(),
                            serde_json::json!({"answer":42})
                        );
                        assert_eq!(response.content(vm).as_bytes(), response.body);
                        for body in [
                            b"{".to_vec(),
                            b"NaN".to_vec(),
                            b"9007199254740992".to_vec(),
                            b"[".repeat(130),
                        ] {
                            assert!(
                                Response {
                                    headers: Headers::default(),
                                    status: 200,
                                    body
                                }
                                .json(vm)
                                .is_err()
                            );
                        }
                        let response = Response {
                            headers: Headers::default(),
                            status: 404,
                            body: vec![255],
                        };
                        assert!(!response.ok());
                        assert_eq!(response.text(), "\u{fffd}");
                        assert!(response.raise_for_status(vm).is_err());
                        assert!(request("GET", "", vm).is_err());
                        assert!(request("GET", &"x".repeat(URL_BYTES + 1), vm).is_err());
                    })
                })
                .unwrap()
                .join()
                .unwrap();
        }

        #[test]
        fn native_exception_factories_ignore_guest_attributes_across_interpreters() {
            std::thread::Builder::new()
                .stack_size(32 * 1024 * 1024)
                .spawn(|| {
                    for iteration in 0..3 {
                        crate::eval::interpreter().enter(|vm| {
                            let scope = vm.new_scope_with_builtins();
                            scope
                                .globals
                                .set_item("iteration", vm.new_pyobj(iteration), vm)
                                .unwrap();
                            vm.run_string(
                                scope.clone(),
                                "import dekopon_requests",
                                "<response-type-init>".to_owned(),
                            )
                            .unwrap();
                            scope
                                .globals
                                .set_item(
                                    "response",
                                    vm.new_pyobj(Response {
                                        headers: Headers::default(),
                                        status: 404,
                                        body: b"invalid".to_vec(),
                                    }),
                                    vm,
                                )
                                .unwrap();
                            vm.run_string(
                                scope,
                                r#"
import dekopon_requests as r
base = r.RequestException
for name, call in [('RequestException', lambda: r.get('')),
                   ('HTTPError', response.raise_for_status),
                   ('JSONDecodeError', response.json)]:
    original = getattr(r, name)
    assert issubclass(original, base)
    assert not hasattr(original, 'marker')
    annotations = original.__annotations__
    assert annotations.get('marker', 0) == iteration
    annotations['marker'] = iteration + 1
    bases, mro = original.__bases__, original.__mro__
    for attribute, value in [('__bases__', (Exception,)), ('__mro__', (Exception,))]:
        try:
            setattr(original, attribute, value)
        except (TypeError, AttributeError):
            pass
        else:
            raise AssertionError('mutable native layout')
    assert original.__bases__ == bases and original.__mro__ == mro
    try:
        original.marker = 'leak'
    except TypeError:
        pass
    else:
        raise AssertionError('mutable class')
    class Malicious(original):
        def __new__(cls, *args):
            raise AssertionError('guest constructor')
        def __init__(self, *args):
            raise AssertionError('guest initializer')
    for replacement in [original, int, 42, Malicious, None]:
        if replacement is None:
            delattr(r, name)
        else:
            setattr(r, name, replacement)
        try:
            call()
        except original as error:
            assert type(error) is original
        else:
            raise AssertionError('missing error')
"#,
                                "<exception-regression>".to_owned(),
                            )
                            .unwrap();
                        });
                    }
                })
                .unwrap()
                .join()
                .unwrap();
        }

        #[test]
        fn json_integer_tokens_never_round_into_floats() {
            std::thread::Builder::new()
                .stack_size(32 * 1024 * 1024)
                .spawn(|| {
                    crate::eval::interpreter().enter(|vm| {
                        for token in [
                            "18446744073709551617",
                            "-9223372036854775809",
                            "9007199254740992",
                            "-9007199254740992",
                            "1e400",
                            "-1e400",
                            "99999999999999999999999999999999999999999999999999",
                        ] {
                            for body in [
                                token.to_owned(),
                                format!("{{\"nested\":[{token}]}}"),
                                format!("{{\"$serde_json::private::Number\":{token}}}"),
                                format!(r#"["\\",{token}]"#),
                                format!(r#"["\"",{token}]"#),
                            ] {
                                assert!(
                                    Response {
                                        headers: Headers::default(),
                                        status: 200,
                                        body: body.into_bytes()
                                    }
                                    .json(vm)
                                    .is_err(),
                                    "{token}"
                                );
                            }
                        }
                        for token in [
                            "9007199254740991",
                            "-9007199254740991",
                            "9007199254740990",
                            "-9007199254740990",
                            "9007199254740992.0",
                            "-9007199254740992.0",
                            "1e30",
                            "1.25",
                            "1E+30",
                            "1e-400",
                            "-0",
                        ] {
                            let value = Response {
                                headers: Headers::default(),
                                status: 200,
                                body: token.as_bytes().to_vec(),
                            }
                            .json(vm)
                            .expect(token);
                            let value = crate::value::py_to_safe_json(&value, vm).unwrap();
                            if token.contains(['.', 'e', 'E']) || token == "-0" {
                                assert!(value.as_number().unwrap().is_f64(), "{token}");
                            } else {
                                assert_eq!(value.as_i64().unwrap(), token.parse::<i64>().unwrap());
                            }
                        }
                    });
                })
                .unwrap()
                .join()
                .unwrap();
        }

        #[test]
        fn json_reserved_key_objects_preserve_json_semantics() {
            std::thread::Builder::new()
                .stack_size(32 * 1024 * 1024)
                .spawn(|| {
                    crate::eval::interpreter().enter(|vm| {
                        for (body, expected) in json_object_cases() {
                            let value = Response {
                                headers: Headers::default(),
                                status: 200,
                                body: body.as_bytes().to_vec(),
                            }
                            .json(vm)
                            .expect(body);
                            assert_eq!(
                                crate::value::py_to_safe_json(&value, vm).unwrap(),
                                expected,
                                "{body}"
                            );
                        }
                    });
                })
                .unwrap()
                .join()
                .unwrap();
        }

        #[test]
        fn response_json_enforces_body_depth_node_limits_and_grammar() {
            use crate::limits::{MAX_DEPTH, MAX_NODES};
            std::thread::Builder::new()
                .stack_size(32 * 1024 * 1024)
                .spawn(|| {
                    crate::eval::interpreter().enter(|vm| {
                        for (body, accepted) in [
                            (
                                format!(
                                    "{}0{}",
                                    "[".repeat(MAX_DEPTH - 1),
                                    "]".repeat(MAX_DEPTH - 1)
                                ),
                                true,
                            ),
                            (
                                format!("{}0{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH)),
                                false,
                            ),
                            (format!("[{}0]", "0,".repeat(MAX_NODES - 2)), true),
                            (format!("[{}0]", "0,".repeat(MAX_NODES - 1)), false),
                            (
                                format!(
                                    "{{{}}}",
                                    (0..MAX_NODES / 2)
                                        .map(|i| format!("\"{i}\":0"))
                                        .collect::<Vec<_>>()
                                        .join(",")
                                ),
                                false,
                            ),
                            (format!("\"{}\"", "x".repeat(BODY_BYTES - 2)), true),
                            (format!("\"{}\"", "x".repeat(BODY_BYTES - 1)), false),
                            ("[".repeat(BODY_BYTES), false),
                            (format!("{}0{}", "[".repeat(1000), "]".repeat(1000)), false),
                            ("1 2".to_owned(), false),
                            ("01".to_owned(), false),
                            ("[1,]".to_owned(), false),
                            ("1e".to_owned(), false),
                            ("--1".to_owned(), false),
                            (r#""\q""#.to_owned(), false),
                            (r#"{"x":1e400}"#.to_owned(), false),
                        ] {
                            assert_eq!(
                                Response {
                                    headers: Headers::default(),
                                    status: 200,
                                    body: body.as_bytes().to_vec()
                                }
                                .json(vm)
                                .is_ok(),
                                accepted,
                                "body length {}",
                                body.len()
                            );
                        }
                    });
                })
                .unwrap()
                .join()
                .unwrap();
        }

        #[test]
        fn outside_invocation_has_no_http_handle() {
            assert!(INVOCATION_HTTP.with(|slot| slot.borrow().is_none()));
        }
    }

    fn request(method: &str, url: &str, vm: &VirtualMachine) -> PyResult<Response> {
        if url.len() > URL_BYTES {
            return Err(exception(vm, error(vm), "URL exceeds 8192 UTF-8 bytes"));
        }
        // crates.io and other public APIs refuse a request without one; scripts set no headers.
        let user_agent = Header::text(
            "user-agent",
            concat!("dekopon-provider-python/", env!("CARGO_PKG_VERSION")),
        )
        .map_err(|_| exception(vm, error(vm), "invalid user-agent"))?;
        let request = Request::new(method, url)
            .map_err(|_| exception(vm, error(vm), "invalid URL"))?
            .with_header(user_agent);
        let response = INVOCATION_HTTP.with(|slot| {
            let handle = slot.borrow();
            let http = handle
                .as_ref()
                .ok_or_else(|| exception(vm, error(vm), "http not granted"))?;
            http.send(request)
                // Stable code only: never copy remote text, URL, or potentially sensitive host detail.
                .map_err(|failure| exception(vm, error(vm), failure.code.as_str()))
        })?;
        if response.body.len() > BODY_BYTES {
            return Err(exception(
                vm,
                error(vm),
                format!(
                    "response exceeds {BODY_BYTES} bytes; none of it was returned. Ask for a smaller page"
                ),
            ));
        }
        Ok(Response {
            status: response.status,
            headers: response.headers.into(),
            body: response.body,
        })
    }
}

// Preflight only, not a JSON parser: serde subsequently validates all grammar and UTF-8.
// Scan the bounded body once, skipping strings (including escaped quotes/backslashes), so integer
// lexemes cannot silently become rounded f64 values. Decimal/exponent tokens are left to serde's
// finite-float decoding. No serde features that reinterpret actual object keys are needed.
fn check_json_limits(body: &[u8]) -> Result<(), crate::value::ConversionError> {
    use crate::{limits::MAX_DEPTH, value::ConversionError};
    let mut depth = 0usize;
    let max = crate::limits::MAX_SAFE_INTEGER.to_string();
    let mut index = 0;
    let mut in_string = false;
    while let Some(&byte) = body.get(index) {
        if in_string {
            match byte {
                b'\\' => index += 1, // The escaped byte cannot end the string.
                b'"' => in_string = false,
                _ => {}
            }
            index += 1;
        } else if byte == b'"' {
            in_string = true;
            index += 1;
        } else if matches!(byte, b'[' | b'{') {
            depth += 1;
            if depth > MAX_DEPTH {
                return Err(ConversionError::new(format!(
                    "value exceeds maximum depth of {MAX_DEPTH}"
                )));
            }
            index += 1;
        } else if matches!(byte, b']' | b'}') {
            depth = depth.saturating_sub(1);
            index += 1;
        } else if matches!(byte, b'-' | b'0'..=b'9') {
            let start = index;
            while body
                .get(index)
                .is_some_and(|byte| matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
            {
                index += 1;
            }
            let token = &body[start..index];
            if !token.iter().any(|byte| matches!(byte, b'.' | b'e' | b'E')) {
                let magnitude = token.strip_prefix(b"-").unwrap_or(token);
                if magnitude.len() > max.len()
                    || (magnitude.len() == max.len() && magnitude > max.as_bytes())
                {
                    return Err(ConversionError::new(format!(
                        "integer must be between -{max} and {max}"
                    )));
                }
            }
        } else {
            index += 1;
        }
    }
    Ok(())
}
