//! Dedicated QuickJS worker. It has no model client, configuration loader,
//! host bindings or module loader. It refuses all invocations outside the
//! same zero-capability LPAC boundary that the parent establishes.
use rquickjs::{Context, Ctx, Runtime, Value as JsValue};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

const VERSION: &str = "rquickjs-0.10.0";
const BOOTSTRAP: &str = include_str!("../runner/bootstrap.js");
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROGRAM_BYTES: usize = 256 * 1024;
const VM_TIMEOUT: Duration = Duration::from_millis(2500);
const VM_MEMORY: usize = 64 * 1024 * 1024;

#[cfg(windows)]
fn native_token() -> anyhow::Result<Value> {
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenAppContainerSid,
            TokenCapabilities, TokenGroups, TokenIsAppContainer, TOKEN_APPCONTAINER_INFORMATION,
            TOKEN_GROUPS, TOKEN_QUERY, PSID,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    fn token_info(token: &OwnedHandle, kind: i32) -> anyhow::Result<Vec<usize>> {
        let mut bytes = 0;
        unsafe { GetTokenInformation(token.as_raw_handle(), kind, null_mut(), 0, &mut bytes) };
        anyhow::ensure!(bytes > 0, "token information unavailable");
        let mut data = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        anyhow::ensure!(
            unsafe {
                GetTokenInformation(
                    token.as_raw_handle(), kind, data.as_mut_ptr().cast(), bytes, &mut bytes,
                )
            } != 0,
            "token information unavailable"
        );
        Ok(data)
    }
    fn sid_text(sid: PSID) -> anyhow::Result<String> {
        let mut text = null_mut();
        anyhow::ensure!(
            unsafe { ConvertSidToStringSidW(sid, &mut text) } != 0,
            "cannot verify token SID"
        );
        let mut len = 0;
        let result = unsafe {
            while *text.add(len) != 0 {
                len += 1;
            }
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            value
        };
        Ok(result)
    }
    let mut raw_token = null_mut();
    anyhow::ensure!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } != 0,
        "cannot inspect own token"
    );
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
    let is_container = token_info(&token, TokenIsAppContainer)?;
    let capabilities = token_info(&token, TokenCapabilities)?;
    let app_sid = token_info(&token, TokenAppContainerSid)?;
    let groups = token_info(&token, TokenGroups)?;
    anyhow::ensure!(
        unsafe { *is_container.as_ptr().cast::<u32>() } == 1
            && unsafe { *capabilities.as_ptr().cast::<u32>() } == 0
            && !unsafe { (*app_sid.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer }.is_null(),
        "zero-capability AppContainer required"
    );
    let groups = unsafe { &*groups.as_ptr().cast::<TOKEN_GROUPS>() };
    let groups = unsafe {
        std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
    };
    const ENABLED: u32 = 4;
    for group in groups {
        anyhow::ensure!(
            group.Attributes & ENABLED == 0 || sid_text(group.Sid)? != "S-1-15-2-1",
            "LPAC opt-out required"
        );
    }
    Ok(json!({
        "app_container": true,
        "zero_capabilities": true,
        "all_application_packages_opted_out": true,
    }))
}

#[cfg(not(windows))]
fn native_token() -> anyhow::Result<Value> {
    anyhow::bail!("native worker requires Windows LPAC")
}

fn failed(code: &str) -> Value {
    json!({ "ok": false, "code": code })
}

fn read_bounded(name: &str, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let file = fs::File::open(name).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn import_keyword(source: &str) -> bool {
    source.split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '$')
        .any(|word| word == "import")
}

fn line_from_stack(stack: &str, phase: &str) -> Option<u32> {
    // The QuickJS default source name is eval_script (occasionally <eval>).
    // Never return arbitrary stack text or exception strings.
    for line in stack.lines().take(20) {
        for marker in ["eval_script:", "<eval>:"] {
            if let Some((_, location)) = line.split_once(marker) {
                let number: String = location.chars().take_while(char::is_ascii_digit).collect();
                let lineno = number.parse::<u32>().ok()?;
                return Some(if phase == "program_initialization" { lineno.saturating_sub(1) } else { lineno });
            }
        }
    }
    None
}

fn evaluation_failed(
    ctx: &Ctx<'_>,
    phase: &str,
    error: rquickjs::Error,
    interrupted: &AtomicBool,
) -> Value {
    let timed_out = interrupted.load(Ordering::Relaxed);
    let mut line = None;
    let summary = if timed_out {
        "execution time limit reached"
    } else if matches!(error, rquickjs::Error::Exception) {
        // Only fixed categorical descriptions and an optional numeric line
        // are exposed. The exception message may contain business data.
        let thrown = ctx.catch();
        if let Some(exception) = thrown.as_exception() {
            line = exception.stack().and_then(|stack| line_from_stack(&stack, phase));
        }
        "uncaught JavaScript exception"
    } else {
        "JavaScript evaluation or result type error"
    };
    let code = if timed_out {
        "vm_timeout".to_owned()
    } else {
        format!("{phase}_failed")
    };
    json!({
        "ok": false,
        "code": code,
        "diagnostic": { "phase": phase, "summary": summary, "line": line }
    })
}

fn run_program() -> Value {
    let Some(input) = read_bounded("input.json", MAX_INPUT_BYTES) else {
        return failed("read_inputs_failed");
    };
    let Some(program) = read_bounded("program.js", MAX_PROGRAM_BYTES) else {
        return failed("read_inputs_failed");
    };
    if import_keyword(&program) {
        return failed("dynamic_loading_forbidden");
    }
    let Ok(runtime) = Runtime::new() else {
        return failed("vm_initialization_failed");
    };
    runtime.set_memory_limit(VM_MEMORY);
    runtime.set_max_stack_size(512 * 1024);
    let interrupted = Arc::new(AtomicBool::new(false));
    let interrupt_flag = interrupted.clone();
    let started = Instant::now();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        let expired = started.elapsed() >= VM_TIMEOUT;
        if expired {
            interrupt_flag.store(true, Ordering::Relaxed);
        }
        expired
    })));
    let Ok(context) = Context::full(&runtime) else {
        return failed("vm_initialization_failed");
    };
    context.with(|ctx| {
        let Ok(input_literal) = serde_json::to_string(&input) else {
            return failed("read_inputs_failed");
        };
        let bootstrap = BOOTSTRAP.replace("__INPUT_JSON_LITERAL__", &input_literal);
        if let Err(error) = ctx.eval::<JsValue, _>(bootstrap) {
            return evaluation_failed(&ctx, "vm_initialization", error, &interrupted);
        }
        if let Err(error) = ctx.eval::<JsValue, _>(format!("\"use strict\";\n{program}")) {
            return evaluation_failed(&ctx, "program_initialization", error, &interrupted);
        }
        let validated = match ctx.eval::<String, _>(
            "this.__lizi_control.validate(typeof validate === 'function' ? validate : null)",
        ) {
            Ok(status) => status,
            Err(error) => return evaluation_failed(&ctx, "validate", error, &interrupted),
        };
        if validated != "passed" {
            return failed(if validated == "missing" { "validate_missing" } else { "validate_rejected" });
        }
        let output_text = match ctx.eval::<Option<String>, _>(
            "this.__lizi_control.transform(typeof transform === 'function' ? transform : null)",
        ) {
            Ok(Some(text)) if text.len() <= MAX_INPUT_BYTES => text,
            Ok(_) => return failed("invalid_output_or_transform_missing"),
            Err(error) => return evaluation_failed(&ctx, "transform", error, &interrupted),
        };
        let Ok(output_literal) = serde_json::to_string(&output_text) else {
            return failed("invalid_output_or_transform_missing");
        };
        let verified = match ctx.eval::<String, _>(format!(
            "this.__lizi_control.verify(typeof verify === 'function' ? verify : null, {output_literal})"
        )) {
            Ok(status) => status,
            Err(error) => return evaluation_failed(&ctx, "verify", error, &interrupted),
        };
        if verified != "passed" {
            return failed(if verified == "missing" { "verify_missing" } else { "verify_rejected" });
        }
        let Ok(output) = serde_json::from_str::<Value>(&output_text) else {
            return failed("invalid_output_or_transform_missing");
        };
        json!({
            "ok": true, "output": output,
            "contract": { "validate": true, "verify": true, "input_unchanged": true, "output_unchanged": true }
        })
    })
}

#[cfg(windows)]
fn kernel_probe() -> Value {
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use windows_sys::Win32::Networking::WinSock::{WSACleanup, WSAStartup, WSADATA};
    let Some(data) = read_bounded("probe.json", 4096) else {
        return failed("kernel_probe_failed");
    };
    let Ok(fixture) = serde_json::from_str::<Value>(&data) else {
        return failed("kernel_probe_failed");
    };
    let Some(sentinel) = fixture["sentinel"].as_str() else { return failed("kernel_probe_failed") };
    let Some(port) = fixture["port"].as_u64().and_then(|value| u16::try_from(value).ok()) else {
        return failed("kernel_probe_failed");
    };
    let inside_read = fixture["probeMarker"] == "synthetic-probe";
    let read_blocked = fs::read(sentinel).is_err();
    let write_blocked = fs::write(sentinel, b"probe-write-should-fail").is_err();
    let mut winsock: WSADATA = unsafe { std::mem::zeroed() };
    // LPAC may deny Winsock initialization itself. Do not use Rust's socket
    // layer in that case; its own lazy Winsock initializer assumes success.
    let startup = unsafe { WSAStartup(0x0202, &mut winsock) };
    let network_denied = if startup != 0 {
        true
    } else {
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let denied = TcpStream::connect_timeout(&target, Duration::from_millis(500)).is_err();
        unsafe { WSACleanup() };
        denied
    };
    json!({
        "ok": true,
        "insideRead": inside_read,
        "outsideReadBlocked": read_blocked,
        "outsideWriteBlocked": write_blocked,
        "network": if network_denied { "denied" } else { "connected" },
        "winsock_startup": startup,
        "loopback_attempted": startup == 0,
    })
}

#[cfg(not(windows))]
fn kernel_probe() -> Value {
    failed("kernel_probe_failed")
}

fn main() {
    // Check before touching input, source, or a runtime context. A direct
    // host invocation cannot be used as an alternative execution path.
    let (mut result, token) = match native_token() {
        Ok(token) => {
            let result = match std::env::args().nth(1).as_deref() {
                Some("run") => run_program(),
                Some("probe") => kernel_probe(),
                _ => failed("invalid_worker_command"),
            };
            (result, token)
        }
        Err(_) => (failed("native_token_required"), Value::Null),
    };
    result["runtime"] = json!(VERSION);
    result["token"] = token;
    let code = if result["ok"] == true { 0 } else { 1 };
    if serde_json::to_writer(io::stdout().lock(), &result).is_err() || io::stdout().flush().is_err() {
        std::process::exit(2);
    }
    std::process::exit(code);
}
