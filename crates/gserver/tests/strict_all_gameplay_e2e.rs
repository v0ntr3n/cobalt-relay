#![forbid(unsafe_code)]
//! Strict All-Gameplay End-to-End Integration Suite (`--strict-all`) for `cobalt-relay` (`gserver`).
//!
//! Exercises EVERY gameplay domain when playing GServer (`vnsg2`) under full strict enforcement:
//!   - `strict_sign = true` (every `/phone/*` MAPI call MUST carry valid `VNSG2_MAPI_APP_KEY` MD5 `sign`)
//!   - `strict_auth_sig = true` (every `/api/login/*` call MUST carry valid GTSDK `ghk` MD5 `sig`)
//!   - `strict_auth_token = true` (`/phone/login` `sessionid` MUST match issued Platform `sessionID`)
//!   - `strict_session = true` (`/phone/gethash` without `PHPSESSID`/`GSESS_ID` MUST return `errornu="102"`)
//!   - `verify_tickets = true` (TCP `user.login` MUST present valid `/phone/gethash` ticket)
//!   - `strict_rpc = true` (zero silent `unsupported_method` pass-throughs; unknown RPCs fail hard)

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gserver::bridge::protocol_to_catalog_amf3;
use gserver::{DaemonConfig, RunningServer};
use gserver_http::{
    compute_account_auth_sig, compute_guest_auth_sig, md5_hex, parse_json, sign_mapi_url,
    JsonValue, DEFAULT_AUTH_SECRET, DEFAULT_GTSDK_GAME_ID, VNSG2_MAPI_APP_KEY,
};
use gserver_protocol::{
    amf3, decode_s2c_frame_batch, zlib_decompress, RpcRequest, S2cEnvelope, ServerRxDecoder, Value,
};
use gserver_rpc_catalog::{
    validate_response_for_method, Amf3Value as CatalogAmf3, RpcResponseEnvelope, BOOTSTRAP_SEQUENCE,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "cobalt_relay_strict_e2e_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn raw_http_get(
    addr: SocketAddr,
    target_path_and_query: &str,
    cookies: &[String],
) -> (u16, Vec<String>, JsonValue) {
    let mut stream = TcpStream::connect(addr).expect("connect HTTP MAPI");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut req = format!(
        "GET {target_path_and_query} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n"
    );
    if !cookies.is_empty() {
        req.push_str(&format!("Cookie: {}\r\n", cookies.join("; ")));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).expect("write HTTP GET");

    let mut resp_bytes = Vec::new();
    stream.read_to_end(&mut resp_bytes).expect("read HTTP resp");
    let resp_str = String::from_utf8_lossy(&resp_bytes);
    let (head, body) = resp_str
        .split_once("\r\n\r\n")
        .expect("valid HTTP CRLFCRLF");
    let mut lines = head.lines();
    let status_line = lines.next().expect("HTTP status line");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut set_cookies = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Set-Cookie") {
                if let Some(pair) = v.trim().split(';').next() {
                    set_cookies.push(pair.trim().to_string());
                }
            }
        }
    }

    let json = parse_json(body.trim()).unwrap_or_else(|e| {
        panic!("expected JSON body from {target_path_and_query}, got error {e}: {body}")
    });
    (status_code, set_cookies, json)
}

fn signed_mapi_target(addr: SocketAddr, path_and_query: &str, ts: i64) -> String {
    let full = sign_mapi_url(
        &format!("http://{addr}{path_and_query}"),
        ts,
        VNSG2_MAPI_APP_KEY,
    );
    full.strip_prefix(&format!("http://{addr}"))
        .unwrap()
        .to_string()
}

struct StrictWireClient {
    stream: TcpStream,
    rx: ServerRxDecoder,
    seq: u64,
    token: String,
    queued_pushes: Vec<S2cEnvelope>,
}

impl StrictWireClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect TCP game server");
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        Self {
            stream,
            rx: ServerRxDecoder::new(),
            seq: 1,
            token: "0".to_string(),
            queued_pushes: Vec::new(),
        }
    }

    fn call_rpc(&mut self, method: &str, args: Vec<Value>, compress_c2s: bool) -> S2cEnvelope {
        self.seq += 1;
        let telemetry = method == "user.stat" || method == "user.guideEvent";
        let cb_name = if telemetry {
            method.to_string()
        } else {
            format!("{method}_{}", self.seq)
        };
        let req = RpcRequest::new(method, args, &self.token, cb_name.clone());
        let wire = req
            .to_lcpacket_frame(compress_c2s)
            .expect("encode 24B LCPacket");
        self.stream.write_all(&wire).expect("send C2S frame");
        self.stream.flush().unwrap();

        let mut buf = [0u8; 8192];
        loop {
            while let Some(frame) = self.rx.next_frame().expect("decode S2C 8B frame") {
                let batch = decode_s2c_frame_batch(&frame).expect("decode S2C envelope batch");
                let mut matched: Option<S2cEnvelope> = None;
                for env in batch.items {
                    if let Some(ref tok) = env.token {
                        if !tok.is_empty() && tok != "0" {
                            self.token = tok.clone();
                        }
                    }
                    if matched.is_none() && env.callback_name.as_deref() == Some(cb_name.as_str()) {
                        matched = Some(env);
                    } else {
                        self.queued_pushes.push(env);
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            let n = self
                .stream
                .read(&mut buf)
                .expect("read S2C response bytes before timeout");
            assert!(n > 0, "unexpected EOF waiting for {cb_name}");
            self.rx.feed(&buf[..n]);
        }
    }

    fn call_ping(&mut self, method: &str) -> S2cEnvelope {
        let req = RpcRequest::new(method, Vec::new(), &self.token, method);
        let wire = req.to_lcpacket_frame(false).unwrap();
        self.stream.write_all(&wire).unwrap();
        self.stream.flush().unwrap();
        let mut buf = [0u8; 4096];
        loop {
            while let Some(frame) = self.rx.next_frame().unwrap() {
                let batch = decode_s2c_frame_batch(&frame).unwrap();
                for env in batch.items {
                    if env.err == "ping" {
                        return env;
                    }
                    self.queued_pushes.push(env);
                }
            }
            let n = self.stream.read(&mut buf).unwrap();
            assert!(n > 0);
            self.rx.feed(&buf[..n]);
        }
    }

    fn drain_pushes(&mut self) -> Vec<S2cEnvelope> {
        while let Some(frame) = self
            .rx
            .next_frame()
            .expect("decode buffered S2C push frame")
        {
            let batch = decode_s2c_frame_batch(&frame).expect("decode buffered push batch");
            self.queued_pushes.extend(batch.items);
        }
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_millis(80)));
        let mut buf = [0u8; 8192];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.rx.feed(&buf[..n]);
                    while let Some(frame) = self.rx.next_frame().expect("decode S2C push frame") {
                        let batch = decode_s2c_frame_batch(&frame).expect("decode push batch");
                        self.queued_pushes.extend(batch.items);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_secs(2)));
        std::mem::take(&mut self.queued_pushes)
    }
}

#[derive(Clone, Debug)]
struct StrictTicket {
    pid: String,
    qid: String,
    uuid: String,
    server_id: String,
    hash: String,
    port: u16,
}

impl StrictTicket {
    fn login_map(&self) -> Value {
        Value::map([
            ("AMF", Value::Int(3)),
            ("pid", Value::String(self.pid.clone())),
            ("qid", Value::String(self.qid.clone())),
            ("hash", Value::String(self.hash.clone())),
            ("serverID", Value::String(self.server_id.clone())),
            ("uuid", Value::String(self.uuid.clone())),
        ])
    }
}

fn strict_auth_guest(http_addr: SocketAddr, device_id: &str) -> StrictTicket {
    let ts = "1795501000";
    let sig = compute_guest_auth_sig(
        DEFAULT_AUTH_SECRET,
        DEFAULT_GTSDK_GAME_ID,
        device_id,
        ts,
    );
    let (_, _, guest_json) = raw_http_get(
        http_addr,
        &format!(
            "/api/login/createUser/guest?deviceID={device_id}&gameID={DEFAULT_GTSDK_GAME_ID}&timestamp={ts}&sig={sig}"
        ),
        &[],
    );
    assert_eq!(
        guest_json.get("errornu").and_then(JsonValue::as_str),
        Some("0")
    );
    let user_id = guest_json
        .get("userID")
        .and_then(JsonValue::as_str)
        .unwrap();
    let session_id = guest_json
        .get("sessionID")
        .and_then(JsonValue::as_str)
        .unwrap();

    let login_target = signed_mapi_target(
        http_addr,
        &format!(
            "/phone/login/?pl=android_vnsg2&gn=vnsg2&os=win32&userid={user_id}&sessionid={session_id}"
        ),
        1_795_501_000,
    );
    let (_, cookies, login_json) = raw_http_get(http_addr, &login_target, &[]);
    assert_eq!(
        login_json.get("errornu").and_then(JsonValue::as_str),
        Some("0")
    );
    let pid = login_json
        .get("pid")
        .and_then(JsonValue::as_scalar_string)
        .unwrap();

    let gethash_target = signed_mapi_target(
        http_addr,
        &format!(
            "/phone/gethash/?pl=android_vnsg2&gn=vnsg2&pid={pid}&group_id=2900161&uuid=uuid_{device_id}"
        ),
        1_795_501_001,
    );
    let (_, _, hash_json) = raw_http_get(http_addr, &gethash_target, &cookies);
    assert_eq!(
        hash_json.get("errornu").and_then(JsonValue::as_str),
        Some("0")
    );
    let qid = hash_json
        .get("qid")
        .and_then(JsonValue::as_scalar_string)
        .unwrap();
    let uuid = hash_json
        .get("uuid")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let server_id = hash_json
        .get("serverID")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let hash = hash_json
        .get("hash")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let port = hash_json
        .get("port")
        .and_then(JsonValue::as_u64)
        .unwrap() as u16;
    StrictTicket {
        pid,
        qid,
        uuid,
        server_id,
        hash,
        port,
    }
}

fn strict_auth_account(
    http_addr: SocketAddr,
    username: &str,
    plaintext_pw: &str,
) -> StrictTicket {
    strict_auth_account_for_group(http_addr, username, plaintext_pw, "2900161")
}

fn strict_auth_account_for_group(
    http_addr: SocketAddr,
    username: &str,
    plaintext_pw: &str,
    group_id: &str,
) -> StrictTicket {
    let ts = "1795501010";
    let pw_md5 = md5_hex(plaintext_pw);
    let sig = compute_account_auth_sig(
        DEFAULT_AUTH_SECRET,
        DEFAULT_GTSDK_GAME_ID,
        username,
        &pw_md5,
        ts,
    );
    let (_, _, acct_json) = raw_http_get(
        http_addr,
        &format!(
            "/api/login/auth/account?u={username}&p={pw_md5}&gameID={DEFAULT_GTSDK_GAME_ID}&timestamp={ts}&sig={sig}"
        ),
        &[],
    );
    assert_eq!(
        acct_json.get("errornu").and_then(JsonValue::as_str),
        Some("0")
    );
    let user_id = acct_json.get("userID").and_then(JsonValue::as_str).unwrap();
    let session_id = acct_json
        .get("sessionID")
        .and_then(JsonValue::as_str)
        .unwrap();

    let login_target = signed_mapi_target(
        http_addr,
        &format!(
            "/phone/login/?pl=android_vnsg2&gn=vnsg2&os=win32&userid={user_id}&sessionid={session_id}"
        ),
        1_795_501_010,
    );
    let (_, cookies, login_json) = raw_http_get(http_addr, &login_target, &[]);
    let pid = login_json
        .get("pid")
        .and_then(JsonValue::as_scalar_string)
        .unwrap();

    let gethash_target = signed_mapi_target(
        http_addr,
        &format!(
            "/phone/gethash/?pl=android_vnsg2&gn=vnsg2&pid={pid}&group_id={group_id}&uuid=uuid_{username}"
        ),
        1_795_501_011,
    );
    let (_, _, hash_json) = raw_http_get(http_addr, &gethash_target, &cookies);
    assert_eq!(
        hash_json.get("errornu").and_then(JsonValue::as_str),
        Some("0")
    );
    let qid = hash_json
        .get("qid")
        .and_then(JsonValue::as_scalar_string)
        .unwrap();
    let uuid = hash_json
        .get("uuid")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let server_id = hash_json
        .get("serverID")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let hash = hash_json
        .get("hash")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let port = hash_json
        .get("port")
        .and_then(JsonValue::as_u64)
        .unwrap() as u16;
    StrictTicket {
        pid,
        qid,
        uuid,
        server_id,
        hash,
        port,
    }
}

fn assert_catalog_valid(method: &str, args: &[Value], env: &S2cEnvelope) {
    let cat_args: Vec<CatalogAmf3> = args.iter().map(protocol_to_catalog_amf3).collect();
    let cat_resp = RpcResponseEnvelope {
        err: env.err.clone(),
        callback_name: env.callback_name.clone().unwrap_or_default(),
        ret: protocol_to_catalog_amf3(&env.ret),
        time: env.time.unwrap_or(1_795_501_000),
        token: env.token.clone().unwrap_or_default(),
    };
    if let Err(violations) = validate_response_for_method(method, &cat_args, &cat_resp, true) {
        panic!("Lua schema violation(s) on {method}: {violations:#?}");
    }
}

fn parse_copper(user_ret: &Value) -> u64 {
    user_ret
        .get_field("copper")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| v.as_i64().map(|n| n as u64))
        })
        .expect("numeric copper in user.getUser")
}

fn sum_bag_template_count(bag_ret: &Value, sub_bag: &str, target_tid: i64) -> i64 {
    let Some(Value::Object(map)) = bag_ret.get_field(sub_bag) else {
        return 0;
    };
    let mut total = 0i64;
    for (_, slot) in map.iter() {
        let tid = slot.get_field("item_template_id").and_then(Value::as_i64);
        let num = slot.get_field("item_num").and_then(Value::as_i64);
        if tid == Some(target_tid) {
            total += num.unwrap_or(0);
        }
    }
    total
}

#[test]
fn strict_all_12_domains_gameplay_security_and_wal_recovery() {
    let tmp = TempDirGuard::new("all12");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict RunningServer");
    let http_addr = server.http_addr;
    let tcp_addr = server.tcp_addr;

    // =========================================================================
    // DOMAIN 1: Strict HTTP MAPI Sign, GTSDK Sig, Token, Cookie `102` & Ticket
    // =========================================================================
    // 1a. Unsigned `/phone/getversion` MUST fail with `err_code = 403`
    let (_, _, unsigned_ver) = raw_http_get(
        http_addr,
        "/phone/getversion?pl=android_vnsg2&gn=vnsg2",
        &[],
    );
    assert_eq!(
        unsigned_ver.get("err_code").and_then(JsonValue::as_i64),
        Some(403),
        "strict_sign must reject unsigned /phone/* queries"
    );

    // 1b. Signed `/phone/getversion`, `/phone/applereview`, `/phone/serverlist`, `/phone/notice`, `/phone/supernotice`
    for path in [
        "/phone/getversion?pl=android_vnsg2&gn=vnsg2&os=win32",
        "/phone/applereview/?pl=android_vnsg2&gn=vnsg2",
        "/phone/serverlist/?pl=android_vnsg2&gn=vnsg2",
        "/phone/notice/?pl=android_vnsg2&gn=vnsg2",
        "/phone/supernotice/?pl=android_vnsg2&gn=vnsg2",
    ] {
        let target = signed_mapi_target(http_addr, path, 1_795_501_000);
        let (st, _, body) = raw_http_get(http_addr, &target, &[]);
        assert_eq!(st, 200, "signed {path} must return HTTP 200");
        assert_ne!(
            body.get("err_code").and_then(JsonValue::as_i64),
            Some(403),
            "signed {path} must pass signature check"
        );
    }

    // 1c. Unsigned `/api/login/createUser/guest` MUST fail under `strict_auth_sig`
    let (_, _, unsigned_guest) = raw_http_get(
        http_addr,
        "/api/login/createUser/guest?deviceID=strict_dev_a&gameID=GCLIENT",
        &[],
    );
    assert_eq!(
        unsigned_guest.get("returnCode").and_then(JsonValue::as_str),
        Some("-3"),
        "strict_auth_sig must reject unsigned guest auth"
    );

    // 1d. `/phone/login` with forged `sessionid` MUST fail under `strict_auth_token`
    let forged_login_target = signed_mapi_target(
        http_addr,
        "/phone/login/?pl=android_vnsg2&gn=vnsg2&os=win32&userid=999999&sessionid=SID_forged",
        1_795_501_002,
    );
    let (_, _, forged_login_json) = raw_http_get(http_addr, &forged_login_target, &[]);
    assert_ne!(
        forged_login_json.get("errornu").and_then(JsonValue::as_str),
        Some("0"),
        "strict_auth_token must reject unissued sessionID"
    );

    // 1e. Authenticate Client A (Guest) & Client B (Account) strictly + verify cookie `102`
    let ticket_a = strict_auth_guest(http_addr, "strict_dev_alpha");
    let pid_a = ticket_a.pid.clone();
    assert_eq!(ticket_a.port, tcp_addr.port());
    let gethash_no_cookie = signed_mapi_target(
        http_addr,
        &format!(
            "/phone/gethash/?pl=android_vnsg2&gn=vnsg2&pid={pid_a}&group_id=2900161&uuid=uuid_x"
        ),
        1_795_501_003,
    );
    let (_, _, err102) = raw_http_get(http_addr, &gethash_no_cookie, &[]);
    assert_eq!(
        err102.get("errornu").and_then(JsonValue::as_str),
        Some("102")
    );

    let ticket_b = strict_auth_account(http_addr, "quanvu_strict", "TamQuoc@2026");

    // 1f. Pre-login TCP negative guards
    let mut client_a = StrictWireClient::connect(tcp_addr);
    let prelogin_get = client_a.call_rpc("user.getUser", vec![], false);
    assert_eq!(prelogin_get.err, "user_not_logged_in");

    let bad_hash_login = client_a.call_rpc(
        "user.login",
        vec![Value::map([
            ("pid", Value::String(pid_a.clone())),
            ("qid", Value::String(ticket_a.qid.clone())),
            ("hash", Value::String("bad_ticket_000".into())),
            ("serverID", Value::String(ticket_a.server_id.clone())),
            ("uuid", Value::String(ticket_a.uuid.clone())),
        ])],
        false,
    );
    assert_eq!(bad_hash_login.err, "invalid_login_hash");

    // Heartbeat `ping` & `user.ping`
    assert_eq!(client_a.call_ping("ping").err, "ping");
    assert_eq!(client_a.call_ping("user.ping").err, "ping");

    // =========================================================================
    // DOMAIN 2: 28-Step MainTown Bootstrap + Strict Unknown RPC Rejection
    // =========================================================================
    let login_args = vec![
        ticket_a.login_map(),
        Value::String(ticket_a.uuid.clone()),
        Value::String("1.0.1194".into()),
    ];
    let env_login = client_a.call_rpc("user.login", login_args.clone(), true);
    assert_catalog_valid("user.login", &login_args, &env_login);

    // Invalid protagonist utid=999 must fail strictly
    let bad_utid = client_a.call_rpc(
        "user.createUser",
        vec![Value::Int(999), Value::String("BadUtid".into())],
        false,
    );
    assert_eq!(bad_utid.err, "invalid_utid");

    let create_a_args = vec![Value::Int(1), Value::String("TriệuTửLong".into())];
    let env_create_a = client_a.call_rpc("user.createUser", create_a_args.clone(), true);
    assert_catalog_valid("user.createUser", &create_a_args, &env_create_a);

    let env_b4_a = client_a.call_rpc("user.getUserBeforLogin", vec![], false);
    let uid_a = env_b4_a
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap() as u64;
    let env_ul_a = client_a.call_rpc("user.userLogin", vec![Value::Int(uid_a as i32)], false);
    assert_eq!(env_ul_a.ret.as_str(), Some("ok"));

    for spec in BOOTSTRAP_SEQUENCE.iter().filter(|s| s.step_order >= 7) {
        let args: Vec<Value> = match spec.method {
            "bag.bagInfo" => vec![Value::empty_array()],
            "copy.getList" => vec![Value::Int(1)],
            "copy.getCopy" => vec![Value::Int(1001)],
            "reward.getRewardList" => vec![Value::Int(0), Value::Int(0)],
            "user.guideEvent" => vec![Value::Int(240)],
            "barrage.enterRoom" => vec![Value::Int(1)],
            "barrage.getBarrageRecord" => vec![Value::Int(1)],
            _ => vec![],
        };
        let resp = client_a.call_rpc(spec.method, args.clone(), spec.step_order % 2 == 0);
        assert_catalog_valid(spec.method, &args, &resp);
    }

    // Strict RPC check: unknown method MUST return `err = "unsupported_method"`!
    let unknown_rpc = client_a.call_rpc("bogus.nonExistentRpc", vec![], false);
    assert_eq!(
        unknown_rpc.err, "unsupported_method",
        "strict_rpc must never swallow unimplemented methods"
    );

    // Bring Client B online on the same server (`QuanVũVIP`)
    let mut client_b = StrictWireClient::connect(tcp_addr);
    client_b.call_rpc("user.login", vec![ticket_b.login_map()], false);
    // Negative: duplicate character name on creation
    let dup_create = client_b.call_rpc(
        "user.createUser",
        vec![Value::Int(2), Value::String("TriệuTửLong".into())],
        false,
    );
    assert_eq!(dup_create.err, "uname_used");

    assert_eq!(
        client_b
            .call_rpc(
                "user.createUser",
                vec![Value::Int(2), Value::String("QuanVũVIP".into())],
                false
            )
            .err,
        "ok"
    );
    let uid_b = client_b
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap() as u64;
    assert_eq!(
        client_b
            .call_rpc("user.userLogin", vec![Value::Int(uid_b as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // =========================================================================
    // DOMAIN 3: Progression, Rename, Stamina/Energy, Copper, HeroBag & VIP Gift
    // =========================================================================
    let _ = client_a.drain_pushes();
    let user0 = client_a.call_rpc("user.getUser", vec![], false).ret;
    let copper0 = parse_copper(&user0);
    let exec0 = user0.get_field("execution").and_then(Value::as_i64).unwrap();
    let energy0 = user0.get_field("energy").and_then(Value::as_i64).unwrap();

    // Negative rename: empty & colliding with Client B
    assert_eq!(
        client_a
            .call_rpc("user.changeUname", vec![Value::String("   ".into())], false)
            .err,
        "invalid_uname"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "user.changeUname",
                vec![Value::String("QuanVũVIP".into())],
                false
            )
            .err,
        "uname_used"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "user.changeUname",
                vec![Value::String("LongĐởmThần".into())],
                false
            )
            .err,
        "ok"
    );

    assert_eq!(
        client_a
            .call_rpc("user.buyCopper", vec![Value::Int(2)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("user.buyExecution", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("user.addEnergy", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("user.openHeroBag", vec![Value::Int(2)], false)
            .err,
        "ok"
    );

    // VIP gifts: starter VIP is 8 -> buying VIP 1 succeeds, re-buying VIP 1 fails, buying VIP 12 fails!
    assert_eq!(
        client_a
            .call_rpc("user.buyVipGift", vec![Value::Int(12)], false)
            .err,
        "vip_too_low"
    );
    assert_eq!(
        client_a
            .call_rpc("user.buyVipGift", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("user.buyVipGift", vec![Value::Int(1)], false)
            .err,
        "vip_gift_already_bought"
    );
    let vip_gifts = client_a.call_rpc("user.getVipGiftInfo", vec![], false);
    assert_eq!(vip_gifts.err, "ok");

    // Client preference `vaConfig` roundtrip
    assert_eq!(
        client_a
            .call_rpc(
                "user.setVaConfig",
                vec![
                    Value::String("music_mute".into()),
                    Value::String("1".into())
                ],
                false
            )
            .err,
        "ok"
    );
    let va_cfg = client_a.call_rpc("user.getVaConfig", vec![], false);
    assert_eq!(
        va_cfg.ret.get_field("music_mute").and_then(Value::as_str),
        Some("1")
    );

    let pushes_d3 = client_a.drain_pushes();
    assert!(
        pushes_d3
            .iter()
            .any(|p| p.callback_name.as_deref() == Some("user.updateUser")),
        "Domain 3 mutations must emit live user.updateUser pushes"
    );
    let user1 = client_a.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(user1.get_field("uname").and_then(Value::as_str), Some("LongĐởmThần"));
    // buyCopper(2) grants +200_000 silver and buyVipGift(1) grants +100_000 silver from vip.db
    assert_eq!(parse_copper(&user1), copper0 + 300_000);
    assert_eq!(
        user1.get_field("execution").and_then(Value::as_i64),
        Some(exec0 + 25)
    );
    assert_eq!(
        user1.get_field("energy").and_then(Value::as_i64),
        Some(energy0 + 10)
    );

    // =========================================================================
    // DOMAIN 4: 42 Sub-Bags, Item Use, Sell, Expand & Fragment Synthesis
    // =========================================================================
    let expand_resp = client_a.call_rpc(
        "bag.openGridByGold",
        vec![Value::Int(5), Value::String("arm".into())],
        false,
    );
    assert_eq!(expand_resp.err, "ok");
    assert_eq!(expand_resp.ret.as_str(), Some("ok"));

    // Inspect bagInfo to verify expanded `gridMaxNum.arm` (200 + 10 = 210) and locate gids for `22102` & `16012`
    let bag_info = client_a.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(
        bag_info
            .get_field("gridMaxNum")
            .and_then(|gm| gm.get_field("arm"))
            .and_then(Value::as_i64),
        Some(250)
    );
    let item_bag = bag_info.get_field("item").expect("item sub-bag");
    let mut gid_22102 = 0i32;
    let mut gid_16012 = 0i32;
    if let Value::Object(map) = item_bag {
        for (k, v) in map.iter() {
            let tid = v.get_field("item_template_id").and_then(Value::as_i64);
            if tid == Some(22102) {
                gid_22102 = k.parse().unwrap();
            } else if tid == Some(16012) {
                gid_16012 = k.parse().unwrap();
            }
        }
    }
    assert!(gid_22102 > 0 && gid_16012 > 0, "starter items must exist in item bag");

    // Negative item use: bad gid + excessive count
    assert_eq!(
        client_a
            .call_rpc(
                "exchange.useItemInBag",
                vec![Value::Int(39999), Value::Int(1)],
                false
            )
            .err,
        "item_not_found"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "exchange.useItemInBag",
                vec![Value::Int(gid_22102), Value::Int(9999)],
                false
            )
            .err,
        "insufficient_item_count"
    );

    let _ = client_a.drain_pushes();
    let use_pill = client_a.call_rpc(
        "exchange.useItemInBag",
        vec![Value::Int(gid_22102), Value::Int(2)],
        false,
    );
    assert_eq!(use_pill.err, "ok");
    assert_eq!(
        use_pill.ret.get_field("execution").and_then(Value::as_i64),
        Some(50)
    );

    let use_by_tpl = client_a.call_rpc(
        "exchange.useItemInBagByTpl",
        vec![Value::Int(22202), Value::Int(3)],
        false,
    );
    assert_eq!(use_by_tpl.err, "ok");

    let sell_resp = client_a.call_rpc(
        "bag.sellItems",
        vec![Value::dense_array(vec![Value::dense_array(vec![
            Value::Int(gid_16012),
            Value::Int(0),
            Value::Int(5),
        ])])],
        false,
    );
    assert_eq!(sell_resp.err, "ok");

    // Compose hero from `50_101` x 30 soul fragments -> summons `htid = 401`
    let compose_hero = client_a.call_rpc(
        "exchange.composeHero",
        vec![Value::Int(50_101), Value::Int(1)],
        false,
    );
    assert_eq!(compose_hero.err, "ok");
    let composed_hid = compose_hero
        .ret
        .get_field("hid")
        .and_then(Value::as_i64)
        .unwrap() as u64;
    assert!(composed_hid > 10_000_001);

    // Negative: composing again with 0 remaining fragments must fail!
    assert_eq!(
        client_a
            .call_rpc(
                "exchange.composeHero",
                vec![Value::Int(50_101), Value::Int(1)],
                false
            )
            .err,
        "insufficient_item_count"
    );

    // Compose equipment from `3_113_001` x 20 arm fragments
    let compose_arm = client_a.call_rpc(
        "exchange.composeArm",
        vec![Value::Int(3_113_001), Value::Int(1)],
        false,
    );
    assert_eq!(compose_arm.err, "ok");
    assert_eq!(compose_arm.ret.as_str(), Some("ok"));
    let bag_after_arm = client_a.call_rpc("bag.bagInfo", vec![], false).ret;
    let (crafted_arm_gid, _) =
        find_bag_entry_by_tid(&bag_after_arm, "arm", 113_001).expect("crafted 113_001 in arm bag");
    assert!((10_001..=30_000).contains(&crafted_arm_gid));

    let pushes_d4 = client_a.drain_pushes();
    assert!(
        pushes_d4
            .iter()
            .any(|p| p.callback_name.as_deref() == Some("bag.update")),
        "Domain 4 mutations must emit bag.update pushes"
    );
    assert!(
        pushes_d4
            .iter()
            .any(|p| p.callback_name.as_deref() == Some("re.hero.new")),
        "exchange.composeHero must emit re.hero.new push"
    );

    // =========================================================================
    // DOMAIN 5: Hero Level-Up, Skill, Breakthrough, Lock Protection & Evolve
    // =========================================================================
    // Negative: leveling protagonist directly must be rejected!
    assert_eq!(
        client_a
            .call_rpc(
                "hero.heroLevelUp",
                vec![Value::Int(10_000_001), Value::Int(1)],
                false
            )
            .err,
        "protagonist_cannot_level_directly"
    );

    let lv_up = client_a.call_rpc(
        "hero.heroLevelUp",
        vec![Value::Int(composed_hid as i32), Value::Int(5)],
        false,
    );
    assert_eq!(lv_up.err, "ok");
    assert_eq!(lv_up.ret.get_field("level").and_then(Value::as_i64), Some(6));

    let sk_up = client_a.call_rpc(
        "hero.skillLevelUp",
        vec![Value::Int(composed_hid as i32), Value::Int(2001)],
        false,
    );
    assert_eq!(sk_up.err, "ok");

    let surmount = client_a.call_rpc(
        "evolve.surmount",
        vec![Value::Int(composed_hid as i32)],
        false,
    );
    assert_eq!(surmount.err, "ok");
    assert_eq!(
        surmount.ret.get_field("upgrade_level").and_then(Value::as_i64),
        Some(1)
    );

    // Summon an extra fodder hero via GM `/hero 305`, lock it, verify sacrifice fails, unlock & evolve!
    assert_eq!(
        client_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/hero 305".into())],
                false
            )
            .err,
        "ok"
    );
    let all_heroes = client_a.call_rpc("hero.getAllHeroes", vec![], false).ret;
    let mut fodder_hid = 0i32;
    let mut partner_hid = 0i32;
    if let Value::Object(hm) = &all_heroes {
        for (k, hv) in hm.iter() {
            if hv.get_field("htid").and_then(Value::as_i64) == Some(305) {
                fodder_hid = k.parse().unwrap();
            }
        }
    }
    assert!(fodder_hid > 0);

    assert_eq!(
        client_a
            .call_rpc("hero.lock", vec![Value::Int(fodder_hid)], false)
            .err,
        "ok"
    );
    let locked_ev = client_a.call_rpc(
        "evolve.doEvolve",
        vec![
            Value::Int(composed_hid as i32),
            Value::dense_array(vec![Value::Int(fodder_hid)]),
        ],
        false,
    );
    assert_eq!(locked_ev.err, "locked_hero_cannot_sacrifice");

    assert_eq!(
        client_a
            .call_rpc("hero.unLock", vec![Value::Int(fodder_hid)], false)
            .err,
        "ok"
    );
    // Negative: GM /hero auto-deployed fodder_hid into squad slot 4, so sacrificing while deployed MUST fail!
    let dep_ev = client_a.call_rpc(
        "evolve.doEvolve",
        vec![
            Value::Int(composed_hid as i32),
            Value::dense_array(vec![Value::Int(fodder_hid)]),
        ],
        false,
    );
    assert_eq!(dep_ev.err, "deployed_hero_cannot_sacrifice");

    // Unset fodder_hid from squad slot 4, then sacrifice succeeds!
    assert_eq!(
        client_a
            .call_rpc("formation.unsetHeroFromPosition", vec![Value::Int(4)], false)
            .err,
        "ok"
    );
    let ok_ev = client_a.call_rpc(
        "evolve.doEvolve",
        vec![
            Value::Int(composed_hid as i32),
            Value::dense_array(vec![Value::Int(fodder_hid)]),
        ],
        false,
    );
    assert_eq!(ok_ev.err, "ok");
    assert_eq!(
        ok_ev.ret.get_field("evolve_level").and_then(Value::as_i64),
        Some(1)
    );

    // =========================================================================
    // DOMAIN 6: 6-Slot Squad, 3x3 Battle Grid, Partner, 9-Slot Arming & Forge
    // =========================================================================
    // Negative: removing protagonist from slot 1 MUST fail!
    assert_eq!(
        client_a
            .call_rpc("formation.unsetHeroFromPosition", vec![Value::Int(1)], false)
            .err,
        "protagonist_cannot_be_removed"
    );

    // Deploy `composed_hid` into squad slot 4 (unlocked because starter level is 10; let's level to 20 via GM first)
    assert_eq!(
        client_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/level 35".into())],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "formation.setHeroToPosition",
                vec![Value::Int(composed_hid as i32), Value::Int(4)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("formation.transHero", vec![Value::Int(2), Value::Int(4)], false)
            .err,
        "ok"
    );

    // Rearrange 3x3 battle grid (`1..=9`) with the exact 4 deployed heroes (`slot 1..4`)
    let squad_arr = client_a.call_rpc("formation.getHeroes", vec![], false).ret;
    let Value::Array { dense: sq, .. } = squad_arr else {
        panic!("expected 6-slot squad array");
    };
    let active_hids: Vec<i64> = sq.iter().filter_map(Value::as_i64).filter(|&h| h > 0).collect();
    assert_eq!(active_hids.len(), 4);

    // Negative: omitting a deployed squad hero in `formation.set` MUST fail!
    let bad_grid = client_a.call_rpc(
        "formation.set",
        vec![Value::map([("1", Value::Int(active_hids[0] as i32))])],
        false,
    );
    assert_eq!(bad_grid.err, "invalid_formation_slot");

    let good_grid = client_a.call_rpc(
        "formation.set",
        vec![Value::map([
            ("1", Value::Int(active_hids[0] as i32)),
            ("4", Value::Int(active_hids[1] as i32)),
            ("7", Value::Int(active_hids[2] as i32)),
            ("9", Value::Int(active_hids[3] as i32)),
        ])],
        false,
    );
    assert_eq!(good_grid.err, "ok");

    // LittleFriend `partner`: summon hero `htid = 309` via GM and assign to partner slot 2
    assert_eq!(
        client_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/hero 309".into())],
                false
            )
            .err,
        "ok"
    );
    if let Value::Object(hm) = client_a.call_rpc("hero.getAllHeroes", vec![], false).ret {
        for (k, hv) in hm.iter() {
            if hv.get_field("htid").and_then(Value::as_i64) == Some(309) {
                partner_hid = k.parse().unwrap();
            }
        }
    }
    assert!(partner_hid > 0);
    assert_eq!(
        client_a
            .call_rpc("formation.openPartner", vec![Value::Int(2)], false)
            .err,
        "ok"
    );
    // Negative: deployed squad hero cannot be placed into partner slot!
    assert_eq!(
        client_a
            .call_rpc(
                "formation.setPartner",
                vec![Value::Int(composed_hid as i32), Value::Int(2)],
                false
            )
            .err,
        "invalid_formation_slot"
    );
    // If GM /hero 309 auto-deployed partner_hid into squad slot 5, unset slot 5 first
    let sq_check = client_a.call_rpc("formation.getHeroes", vec![], false).ret;
    if let Value::Array { dense: sq_slots, .. } = sq_check {
        for (idx, v) in sq_slots.iter().enumerate() {
            if v.as_i64() == Some(i64::from(partner_hid)) {
                assert_eq!(
                    client_a
                        .call_rpc(
                            "formation.unsetHeroFromPosition",
                            vec![Value::Int((idx + 1) as i32)],
                            false
                        )
                        .err,
                    "ok"
                );
            }
        }
    }
    assert_eq!(
        client_a
            .call_rpc(
                "formation.setPartner",
                vec![Value::Int(partner_hid), Value::Int(2)],
                false
            )
            .err,
        "ok"
    );

    // Equipment (`arming`) + Forge: locate starter weapon `112_001` (`20001`) and treasure `182_001` (`10001`)
    let bag_now = client_a.call_rpc("bag.bagInfo", vec![], false).ret;
    let mut starter_wpn_gid = 0i32;
    let mut starter_trs_gid = 0i32;
    if let Some(Value::Object(am)) = bag_now.get_field("arm") {
        for (k, v) in am.iter() {
            if v.get_field("item_template_id").and_then(Value::as_i64) == Some(112_001) {
                starter_wpn_gid = k.parse().unwrap();
            }
        }
    }
    if let Some(Value::Object(tm)) = bag_now.get_field("treasure") {
        for (k, v) in tm.iter() {
            if v.get_field("item_template_id").and_then(Value::as_i64) == Some(182_001) {
                starter_trs_gid = k.parse().unwrap();
            }
        }
    }
    assert!(starter_wpn_gid > 0 && starter_trs_gid > 0);

    // Negative: equipping a Treasure (`182_001`) into Weapon slot `1` MUST fail with `equip_type_mismatch`!
    assert_eq!(
        client_a
            .call_rpc(
                "formation.addArming",
                vec![
                    Value::Int(1),
                    Value::Int(1),
                    Value::Int(starter_trs_gid),
                ],
                false
            )
            .err,
        "equip_type_mismatch"
    );

    // Equip Weapon `112_001` onto slot 1 equip_slot 1, and Treasure `182_001` onto slot 1 equip_slot 5
    assert_eq!(
        client_a
            .call_rpc(
                "formation.addArming",
                vec![
                    Value::Int(1),
                    Value::Int(1),
                    Value::Int(starter_wpn_gid),
                ],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "formation.addArming",
                vec![
                    Value::Int(1),
                    Value::Int(5),
                    Value::Int(starter_trs_gid),
                ],
                false
            )
            .err,
        "ok"
    );

    // Reinforce slot 1 arming via `forge.autoReinforceArm` + reinforce `crafted_arm_gid` in bag via `forge.upgradeArm`
    let auto_rf = client_a.call_rpc("forge.autoReinforceArm", vec![Value::Int(1)], false);
    assert_eq!(auto_rf.err, "ok");
    if let Value::Object(ref step_map) = auto_rf.ret {
        let (_, first_step) = step_map.iter().next().expect("reinforced weapon entry");
        assert!(first_step.get_field("level").and_then(Value::as_i64).unwrap_or(0) > 1);
        assert!(first_step.get_field("upLevel").and_then(Value::as_i64).unwrap_or(0) >= 1);
    } else {
        panic!("expected ArmProxy autoReinforceArm map keyed by item_id, got {:?}", auto_rf.ret);
    }
    let bag_rf = client_a.call_rpc(
        "forge.upgradeArm",
        vec![Value::Int(crafted_arm_gid), Value::Int(3)],
        false,
    );
    assert_eq!(bag_rf.err, "ok");
    assert_eq!(
        bag_rf
            .ret
            .get_field("reinforce_level")
            .and_then(Value::as_i64),
        Some(4)
    );

    // Transfer weapon from squad slot 1 -> squad slot 2, then unequip Treasure from slot 1 back to bag!
    assert_eq!(
        client_a
            .call_rpc(
                "formation.transferArming",
                vec![Value::Int(1), Value::Int(2), Value::Int(1)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "formation.removeArming",
                vec![Value::Int(1), Value::Int(5)],
                false
            )
            .err,
        "ok"
    );

    // Re-equip crafted weapon `101_102` onto slot 1 so both slot 1 and slot 2 carry reinforced weapons!
    assert_eq!(
        client_a
            .call_rpc(
                "formation.addArming",
                vec![Value::Int(1), Value::Int(1), Value::Int(crafted_arm_gid)],
                false
            )
            .err,
        "ok"
    );

    // Cross-player inspection: Client B inspects Client A (`formation.getOtherPositionInfo`)
    let inspect_a = client_b.call_rpc(
        "formation.getOtherPositionInfo",
        vec![Value::Int(uid_a as i32)],
        false,
    );
    assert_eq!(inspect_a.err, "ok");
    assert_eq!(
        inspect_a.ret.get_field("uname").and_then(Value::as_str),
        Some("LongĐởmThần")
    );

    // =========================================================================
    // DOMAIN 7: Multiplayer Town, RoyalCity & Castle Buildings
    // =========================================================================
    let _ = client_a.drain_pushes();
    let _ = client_b.drain_pushes();
    assert_eq!(
        client_a.call_rpc("city.enter", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(
        client_b.call_rpc("city.enter", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert!(client_a
        .drain_pushes()
        .iter()
        .any(|p| p.callback_name.as_deref() == Some("town.addPlayer")));
    assert_eq!(
        client_b
            .call_rpc("town.move", vec![Value::Int(520), Value::Int(240)], false)
            .err,
        "ok"
    );
    assert!(client_a
        .drain_pushes()
        .iter()
        .any(|p| p.callback_name.as_deref() == Some("town.move")));

    for method in [
        "city.getEnterList",
        "castle.getInfo",
        "hall.getInfo",
        "market.getInfo",
        "workshop.getInfo",
        "smithy.getInfo",
    ] {
        assert_eq!(client_a.call_rpc(method, vec![], false).err, "ok");
    }
    assert_eq!(
        client_a.call_rpc("castle.levelUp", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client_b
            .call_rpc("royalcity.enter", vec![Value::Int(300), Value::Int(200)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_b
            .call_rpc("royalcity.move", vec![Value::Int(350), Value::Int(210)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_b.call_rpc("royalcity.leave", vec![], false).err,
        "ok"
    );

    // =========================================================================
    // DOMAIN 8: Multi-Channel Chat, Private Whisper & GM Slash Commands
    // =========================================================================
    let _ = client_b.drain_pushes();
    assert_eq!(
        client_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("Chiến trường Xích Bích mở cửa!".into())],
                true
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "chat.sendPersonal",
                vec![
                    Value::String("QuanVũVIP".into()),
                    Value::Int(1),
                    Value::String("Nhị đệ giữ vững Kinh Châu!".into()),
                ],
                false
            )
            .err,
        "ok"
    );
    let b_chat_pushes = client_b.drain_pushes();
    assert!(
        b_chat_pushes
            .iter()
            .filter(|p| p.callback_name.as_deref() == Some("re.chat.getMsg"))
            .count()
            >= 2,
        "Client B must receive both world broadcast and personal whisper pushes"
    );
    let personal_hist = client_b.call_rpc("chat.getPersonalLastMsgs", vec![], false);
    assert_eq!(personal_hist.err, "ok");

    // =========================================================================
    // DOMAIN 9: Mail Box, Reward Center & Gift Code Redemption
    // =========================================================================
    assert_eq!(
        client_a
            .call_rpc(
                "mail.sendMail",
                vec![
                    Value::Int(uid_b as i32),
                    Value::String("Quân lệnh".into()),
                    Value::String("Xuất binh chinh phạt Bắc Ngụy".into()),
                ],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(client_b.call_rpc("mail.getMailList", vec![], false).err, "ok");
    assert_eq!(client_b.call_rpc("mail.readAllMail", vec![], false).err, "ok");

    let rlist = client_a.call_rpc(
        "reward.getRewardList",
        vec![Value::Int(0), Value::Int(50)],
        false,
    );
    let Value::Array { dense: rewards, .. } = &rlist.ret else {
        panic!("expected reward list array");
    };
    let rid = rewards[0].get_field("rid").and_then(Value::as_i64).unwrap() as i32;
    assert_eq!(
        client_a
            .call_rpc(
                "reward.receiveByRidArr",
                vec![Value::dense_array(vec![Value::Int(rid)])],
                false
            )
            .err,
        "ok"
    );
    // Negative: claiming the same `rid` twice must fail!
    assert_ne!(
        client_a
            .call_rpc(
                "reward.receiveByRidArr",
                vec![Value::dense_array(vec![Value::Int(rid)])],
                false
            )
            .err,
        "ok"
    );

    assert_eq!(
        client_a
            .call_rpc(
                "reward.giftByCode",
                vec![Value::String("GSERVERVIP888".into())],
                false
            )
            .err,
        "ok"
    );
    // Negative: duplicate giftcode redemption must fail!
    assert_ne!(
        client_a
            .call_rpc(
                "reward.giftByCode",
                vec![Value::String("GSERVERVIP888".into())],
                false
            )
            .err,
        "ok"
    );

    // =========================================================================
    // DOMAIN 10: Tavern Gacha (`raffle.*`) & Shops (`shop.*`)
    // =========================================================================
    assert_eq!(client_a.call_rpc("raffle.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client_a
            .call_rpc("raffle.buyRaffleToken", vec![Value::Int(5)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("raffle.raffle", vec![Value::Int(2)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("raffle.multiRaffle", vec![Value::Int(2)], false)
            .err,
        "ok"
    );
    assert_eq!(client_a.call_rpc("raffle.raffleHot", vec![], false).err, "ok");
    assert_eq!(
        client_a
            .call_rpc("raffle.refreshHotByHand", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("raffle.raffleRed", vec![Value::Int(1)], false)
            .err,
        "ok"
    );

    let shop_info = client_a.call_rpc("shop.getInfo", vec![Value::Int(1)], false);
    let gk = shop_info
        .ret
        .get_field("goods_key")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert_eq!(
        client_a
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(1),
                    Value::String(gk),
                    Value::Int(1),
                    Value::Int(101),
                    Value::Int(1),
                ],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("shop.refresh", vec![Value::Int(1)], false)
            .err,
        "ok"
    );

    // =========================================================================
    // DOMAIN 11: PvE Campaign (`copy.*`) + Zlib Battle Replay (`battle.getRecord`)
    // =========================================================================
    let atk = client_a.call_rpc(
        "copy.attack",
        vec![Value::Int(1001), Value::Int(100101)],
        false,
    );
    assert_eq!(atk.err, "ok");
    let brid = atk.ret.get_field("brid").and_then(Value::as_i64).unwrap() as i32;
    let rec = client_a.call_rpc("battle.getRecord", vec![Value::Int(brid)], false);
    let raw_rec = zlib_decompress(rec.ret.as_bytes().unwrap()).unwrap();
    let (rec_amf, _) = amf3::decode(&raw_rec).unwrap();
    assert_eq!(rec_amf.get_field("appraisal").and_then(Value::as_i64), Some(50));

    // Negative: nonexistent battle record ID must fail strictly!
    assert_eq!(
        client_a
            .call_rpc("battle.getRecord", vec![Value::Int(999_999)], false)
            .err,
        "battle_record_not_found"
    );

    assert_eq!(
        client_a
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100101), Value::empty_array()],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "copy.sweep",
                vec![Value::Int(1001), Value::Int(100101), Value::Int(2)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc(
                "copy.oneKeyResetAtk",
                vec![Value::Int(1001), Value::Int(100101)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("copy.fetchBoxReward", vec![Value::Int(1001), Value::Int(100101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a.call_rpc("copy.fetchFresherReward", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client_a.call_rpc("copy.fetchFresherReward", vec![], false).err,
        "already_claimed"
    );

    // =========================================================================
    // DOMAIN 12: PvP Arena, Daily Sign-In, Online Rewards & Cold WAL Restart
    // =========================================================================
    let _ = client_b.call_rpc("arena.enterArena", vec![], false);
    let _ = client_a.call_rpc("arena.enterArena", vec![], false);
    let _ = client_b.drain_pushes();

    let ch = client_a.call_rpc(
        "arena.challenge",
        vec![
            Value::Int(17),
            Value::Int(16),
            Value::Int(0),
            Value::String("QuanVũVIP".into()),
        ],
        false,
    );
    assert_eq!(ch.err, "ok");
    assert_eq!(ch.ret.get_field("position").and_then(Value::as_i64), Some(16));
    assert!(client_b
        .drain_pushes()
        .iter()
        .any(|p| p.callback_name.as_deref() == Some("re.arena.dataRefresh")));

    assert_eq!(
        client_a
            .call_rpc("arena.quickChallenge", vec![Value::Int(16), Value::Int(15)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("arena.buyChallengeTimes", vec![Value::Int(2)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("arena.fetchChallengeNumReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("arena.fetchChallengeNumReward", vec![Value::Int(1)], false)
            .err,
        "already_claimed"
    );

    assert_eq!(client_a.call_rpc("sign.signToday", vec![], false).err, "ok");
    assert_ne!(
        client_a.call_rpc("sign.signToday", vec![], false).err,
        "ok",
        "double daily sign-in must be rejected"
    );
    assert_eq!(
        client_a
            .call_rpc("sign.gainVipSignReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("sign.gainRechargeSignReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a
            .call_rpc("online.fetchOnlineReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );

    // Snapshot final Client A state before cold server shutdown
    let snap_user = client_a.call_rpc("user.getUser", vec![], false).ret;
    let snap_gold = snap_user.get_field("gold").and_then(Value::as_i64).unwrap();
    let snap_fc = snap_user
        .get_field("fight_force")
        .or_else(|| snap_user.get_field("fc"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    drop(client_a);
    drop(client_b);
    server.shutdown();

    // Cold-restart `RunningServer` over the exact same `data_dir` under `--strict-all`
    let server2 = RunningServer::start(cfg).expect("cold restart strict RunningServer");
    let ticket_a2 = strict_auth_guest(server2.http_addr, "strict_dev_alpha");
    let mut client_a2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        client_a2
            .call_rpc("user.login", vec![ticket_a2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_a2
            .call_rpc("user.userLogin", vec![Value::Int(uid_a as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    let after_user = client_a2.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(
        after_user.get_field("uname").and_then(Value::as_str),
        Some("LongĐởmThần")
    );
    assert_eq!(after_user.get_field("level").and_then(Value::as_i64), Some(35));
    assert_eq!(
        after_user.get_field("gold").and_then(Value::as_i64),
        Some(snap_gold)
    );
    let after_fc = after_user
        .get_field("fight_force")
        .or_else(|| after_user.get_field("fc"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    assert_eq!(after_fc, snap_fc);

    // Verify composed, leveled, evolved &突破 hero + partner + reinforced arming + 3x3 grid all survived!
    let after_pos = client_a2
        .call_rpc("formation.getPositionInfo", vec![], false)
        .ret;
    let after_hero = after_pos
        .get_field("allHeros")
        .and_then(|m| m.get_field(&composed_hid.to_string()))
        .expect("composed hero persisted");
    assert_eq!(after_hero.get_field("level").and_then(Value::as_i64), Some(6));
    assert_eq!(
        after_hero.get_field("evolve_level").and_then(Value::as_i64),
        Some(1)
    );
    assert_eq!(
        after_hero.get_field("upgrade_level").and_then(Value::as_i64),
        Some(1)
    );

    let after_grid = client_a2.call_rpc("formation.get", vec![], false).ret;
    let mut grid_contains_composed = false;
    if let Some(Value::Object(gm)) = after_grid.get_field("grid_formation") {
        for (_, v) in gm.iter() {
            if v.as_i64() == Some(composed_hid as i64) {
                grid_contains_composed = true;
            }
        }
    }
    assert!(
        grid_contains_composed,
        "composed & deployed hero must remain in 3x3 battle grid after cold restart"
    );

    // VIP 1 gift must still be marked bought after cold restart!
    assert_eq!(
        client_a2
            .call_rpc("user.buyVipGift", vec![Value::Int(1)], false)
            .err,
        "vip_gift_already_bought"
    );

    drop(client_a2);
    server2.shutdown();
}

#[test]
fn issue_3_flow_a_copy_battle_and_flow_b_act_star_gift_claim_live_e2e() {
    let tmp = TempDirGuard::new("issue3_flows");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict RunningServer");
    let (http_addr, tcp_addr) = (server.http_addr, server.tcp_addr);

    let login_and_enter = |http: SocketAddr,
                           tcp: SocketAddr,
                           dev: &str,
                           utid: i32,
                           uname: &str,
                           existing_uid: Option<u64>|
     -> (StrictWireClient, String, u64) {
        let ticket = strict_auth_guest(http, dev);
        let pid = ticket.pid.clone();
        let mut cli = StrictWireClient::connect(tcp);
        let login_env = cli.call_rpc("user.login", vec![ticket.login_map()], true);
        assert_eq!(login_env.err, "ok");
        let uid = if let Some(u) = existing_uid {
            u
        } else {
            let cu = cli.call_rpc(
                "user.createUser",
                vec![Value::Int(utid), Value::String(uname.into())],
                false,
            );
            assert_eq!(cu.err, "ok");
            cli.call_rpc("user.getUserBeforLogin", vec![], false)
                .ret
                .get_field("uid")
                .and_then(Value::as_i64)
                .unwrap() as u64
        };
        assert_eq!(
            cli.call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
                .ret
                .as_str(),
            Some("ok")
        );
        (cli, pid, uid)
    };

    // Client A (promoted to Lv.35 + deployed companion) & Client B (stays at starter Lv.10)
    let (mut client_a, _pid_a, uid_a) =
        login_and_enter(http_addr, tcp_addr, "issue3_player_alpha", 1, "ChiếnThầnA6", None);
    let (mut client_b, _pid_b, _uid_b) =
        login_and_enter(http_addr, tcp_addr, "issue3_player_beta", 2, "TânThủB1", None);

    assert_eq!(
        client_a
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/level 35".into())], false)
            .err,
        "ok"
    );
    let comp_hero = client_a.call_rpc("exchange.composeHero", vec![Value::Int(50_101), Value::Int(1)], false);
    assert_eq!(comp_hero.err, "ok");
    let comp_hid = comp_hero.ret.get_field("hid").and_then(Value::as_i64).unwrap() as i32;
    assert_eq!(
        client_a
            .call_rpc("formation.setHeroToPosition", vec![Value::Int(comp_hid), Value::Int(2)], false)
            .err,
        "ok"
    );
    let _ = client_a.drain_pushes();

    // === FLOW A: Copy Battle (`copy.attack` + `copy.pass`) Live E2E ===
    for (ch_id, cp_id) in [(0, 0), (1001, 200_101)] {
        assert_eq!(
            client_a.call_rpc("copy.attack", vec![Value::Int(ch_id), Value::Int(cp_id)], false).err,
            "invalid_copy_stage"
        );
    }

    let pre_user = client_a.call_rpc("user.getUser", vec![], false).ret;
    let pre_exec = pre_user.get_field("execution").and_then(Value::as_i64).unwrap();
    let _pre_exp = pre_user.get_field("exp").and_then(Value::as_i64).unwrap();
    let pre_copper = parse_copper(&pre_user) as i64;
    let pre_soul = pre_user.get_field("hero_soul").and_then(Value::as_i64).unwrap();
    let pre_gold = pre_user.get_field("gold").and_then(Value::as_i64).unwrap();
    let pre_bag = client_a.call_rpc("bag.bagInfo", vec![], false).ret;
    let pre_17002 = sum_bag_template_count(&pre_bag, "item", 17_002);
    let pre_16012 = sum_bag_template_count(&pre_bag, "item", 16_012);

    let atk_args = vec![Value::Int(1001), Value::Int(100_101)];
    let atk = client_a.call_rpc("copy.attack", atk_args.clone(), false);
    assert_eq!(atk.err, "ok");
    assert_catalog_valid("copy.attack", &atk_args, &atk);
    assert_eq!(atk.ret.get_field("ret").and_then(Value::as_str), Some("ok"));
    let brid = atk.ret.get_field("brid").and_then(Value::as_i64).unwrap();
    assert!(brid > 0);
    assert_eq!(atk.ret.get_field("appraisal").and_then(Value::as_i64), Some(50));

    let atk_drop = atk.ret.get_field("drop").expect("drop dictionary");
    assert_eq!(atk_drop.get_field("copper").and_then(Value::as_i64), Some(1750));
    assert_eq!(atk_drop.get_field("soul").and_then(Value::as_i64), Some(60));
    assert_eq!(
        atk_drop.get_field("item").and_then(|m| m.get_field("17002")).and_then(Value::as_i64),
        Some(1)
    );

    let battle_info = atk.ret.get_field("battleInfo").expect("battleInfo");
    assert_eq!(battle_info.get_field("isPVP").and_then(Value::as_i64), Some(0));
    for team_key in ["arrTeam1", "arrTeam2"] {
        let Value::Object(heroes) = battle_info
            .get_field(team_key)
            .and_then(|t| match t {
                Value::Array { dense, .. } => dense.first(),
                other => other.get_field("1"),
            })
            .and_then(|t| t.get_field("arrHero"))
            .expect("arrHero")
        else {
            panic!("expected {team_key}[0].arrHero object");
        };
        if team_key == "arrTeam1" {
            assert_eq!(heroes.iter().count(), 3);
        }
        for (_, unit) in heroes.iter() {
            let Value::Array { dense: skills, .. } = unit.get_field("arrSkill").expect("arrSkill")
            else {
                panic!("expected arrSkill array");
            };
            assert_eq!(skills.len(), 2);
            let Value::Array { dense: s0, .. } = &skills[0] else { panic!("skill 0") };
            let Value::Array { dense: s1, .. } = &skills[1] else { panic!("skill 1") };
            let htid = unit.get_field("htid").and_then(Value::as_i64).unwrap_or(0);
            if team_key == "arrTeam1" {
                let resolved = gserver_data::resolve_hero_battle_skills(htid as u32);
                let expected = match htid {
                    1 => (102, 101),
                    2 => (104, 103),
                    101 => (10102, 10101),
                    401 => (40102, 40101),
                    406 => (40602, 40601),
                    426 => (42602, 42601),
                    _ => (resolved.normal_skill_id as i64, resolved.rage_skill_id as i64),
                };
                assert!(!resolved.used_normal_fallback && !resolved.used_rage_fallback);
                assert_eq!((s0[0].as_i64(), s1[0].as_i64()), (Some(expected.0), Some(expected.1)));
                assert_ne!(s0[0].as_i64(), Some(1001));
                assert_ne!(s1[0].as_i64(), Some(2001));
                assert_ne!(s0[0].as_i64(), Some(1201));
            } else {
                let (exp_n, exp_r) = gserver_data::resolve_unit_or_monster_battle_skills(htid as u32);
                assert_eq!((s0[0].as_i64(), s1[0].as_i64()), (Some(i64::from(exp_n)), Some(i64::from(exp_r))));
                assert_ne!(exp_n, 1001);
                assert_ne!(exp_r, 2001);
            }
        }
    }

    let raw_fight_ret = zlib_decompress(atk.ret.get_field("fightRet").and_then(Value::as_bytes).unwrap()).unwrap();
    let (fight_report, _) = amf3::decode(&raw_fight_ret).unwrap();
    assert_eq!(fight_report.get_field("brid").and_then(Value::as_i64), Some(brid));
    assert_eq!(fight_report.get_field("appraisal").and_then(Value::as_i64), Some(50));
    if let Some(Value::Array { dense: rq, .. }) = fight_report.get_field("rageQueue") {
        for step in rq {
            let rq_sid = step.get_field("skillId").and_then(Value::as_i64).unwrap_or(0);
            assert!(
                rq_sid > 0 && rq_sid != 1201 && gserver_data::is_validated_skill_id(rq_sid as u32),
                "unexpected rageQueue skillId {rq_sid}"
            );
        }
    }
    let rec_env = client_a.call_rpc("battle.getRecord", vec![Value::Int(brid as i32)], false);
    assert_eq!(rec_env.err, "ok");
    let (rec_amf, _) = amf3::decode(&zlib_decompress(rec_env.ret.as_bytes().unwrap()).unwrap()).unwrap();
    assert_eq!(rec_amf.get_field("appraisal").and_then(Value::as_i64), Some(50));

    let _ = client_a.drain_pushes();
    let pass_args = vec![Value::Int(1001), Value::Int(100_101), Value::empty_array()];
    let pass_env = client_a.call_rpc("copy.pass", pass_args.clone(), false);
    assert_eq!(pass_env.err, "ok");
    assert_catalog_valid("copy.pass", &pass_args, &pass_env);
    assert_eq!(pass_env.ret.get_field("battle_result").and_then(Value::as_i64), Some(1));
    assert_eq!(pass_env.ret.get_field("star").and_then(Value::as_i64), Some(3));
    assert_eq!(pass_env.ret.get_field("exp").and_then(Value::as_i64), Some(2100));
    let pass_pushes = client_a.drain_pushes();
    assert!(pass_pushes.iter().any(|p| p.callback_name.as_deref() == Some("user.updateUser")));
    assert!(pass_pushes.iter().any(|p| p.callback_name.as_deref() == Some("bag.update")));

    // Locked stage 100106 must be rejected before clearing 100102 -> 100103 -> 100105
    assert_eq!(
        client_a
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_106)], false)
            .err,
        "stage_locked"
    );
    for st in [100_102, 100_103, 100_105, 100_106] {
        assert_eq!(
            client_a
                .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(st)], false)
                .err,
            "ok"
        );
        assert_eq!(
            client_a
                .call_rpc(
                    "copy.pass",
                    vec![Value::Int(1001), Value::Int(st), Value::empty_array()],
                    false
                )
                .err,
            "ok"
        );
    }
    assert_eq!(client_a.call_rpc("copy.fetchPrize", vec![Value::Int(1001), Value::Int(0)], false).err, "ok");
    assert_eq!(
        client_a.call_rpc("copy.fetchPrize", vec![Value::Int(1001), Value::Int(0)], false).err,
        "prize_already_claimed"
    );

    let exp_curve = gserver_data::exp_curve_by_id(1).expect("protagonist exp curve 1");
    let mut expected_lv = 35u32;
    let mut expected_exp = exp_curve.total_exp_for_level(expected_lv);
    for _ in 0..5 {
        expected_exp = expected_exp.saturating_add(u64::from(expected_lv) * 60);
        expected_lv = exp_curve.level_from_total_exp(expected_exp, expected_lv).min(200);
    }

    let mid_user = client_a.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(mid_user.get_field("execution").and_then(Value::as_i64), Some(pre_exec - 30));
    assert_eq!(
        mid_user.get_field("level").and_then(Value::as_i64),
        Some(i64::from(expected_lv))
    );
    assert_eq!(
        mid_user.get_field("exp").and_then(Value::as_i64),
        Some(expected_exp as i64)
    );
    assert_eq!(
        parse_copper(&mid_user) as i64,
        pre_copper + 1750 + 2000 + 2250 + 2750 + 3000
    );
    assert_eq!(
        mid_user.get_field("hero_soul").and_then(Value::as_i64),
        Some(pre_soul + 60 + 70 + 80 + 100 + 110)
    );
    assert_eq!(mid_user.get_field("gold").and_then(Value::as_i64), Some(pre_gold + 100));
    let mid_bag = client_a.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(sum_bag_template_count(&mid_bag, "item", 17_002), pre_17002 + 5);
    assert_eq!(sum_bag_template_count(&mid_bag, "item", 16_012), pre_16012 + 1);

    let copy_list = client_a.call_rpc("copy.getList", vec![Value::Int(1)], false);
    assert_eq!(copy_list.err, "ok");
    assert_catalog_valid("copy.getList", &[Value::Int(1)], &copy_list);
    let c1001 = copy_list.ret.get_field("copyData").and_then(|cd| cd.get_field("1001")).unwrap();
    assert_eq!(c1001.get_field("star").and_then(Value::as_i64), Some(15));
    assert_eq!(c1001.get_field("pass_strongh").and_then(Value::as_i64), Some(5));
    assert_eq!(c1001.get_field("prize").and_then(Value::as_i64), Some(1));
    assert!(copy_list.ret.get_field("copyData").and_then(|cd| cd.get_field("1002")).is_some());

    // === FLOW B: ActStar Gift Claim (`activityStarPlayOpen.receiveGift`) Live E2E ===
    let star_init = client_a.call_rpc("activityStarPlayOpen.getInfo", vec![], false);
    assert_eq!(star_init.err, "ok");
    assert_catalog_valid("activityStarPlayOpen.getInfo", &[], &star_init);
    assert!(matches!(star_init.ret, Value::Array { ref dense, ref assoc } if dense.is_empty() && assoc.is_empty()));

    for bad_id in [0, -1, 99] {
        assert_eq!(
            client_a.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(bad_id)], false).err,
            "invalid_gift_id"
        );
    }
    assert_eq!(
        client_b.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(3)], false).err,
        "level_not_enough"
    );
    for locked_id in [5, 6] {
        assert_eq!(
            client_a.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(locked_id)], false).err,
            "level_not_enough"
        );
    }

    let pre_star_gold = mid_user.get_field("gold").and_then(Value::as_i64).unwrap();
    let pre_star_copper = parse_copper(&mid_user) as i64;
    let pre_10010 = sum_bag_template_count(&mid_bag, "item", 10_010);
    let pre_22202 = sum_bag_template_count(&mid_bag, "item", 22_202);
    let pre_50406 = sum_bag_template_count(&mid_bag, "soul", 50_406);

    let _ = client_a.drain_pushes();
    let g1 = client_a.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(1)], false);
    assert_eq!(g1.err, "ok");
    assert_catalog_valid("activityStarPlayOpen.receiveGift", &[Value::Int(1)], &g1);
    assert_eq!(g1.ret.get_field("id").and_then(Value::as_i64), Some(1));
    let Value::Array { dense: g1_rw, .. } = g1.ret.get_field("reward").unwrap() else { panic!("reward") };
    assert_eq!(g1_rw.len(), 4);
    let star_pushes = client_a.drain_pushes();
    assert!(star_pushes.iter().any(|p| p.callback_name.as_deref() == Some("user.updateUser")));
    assert!(star_pushes.iter().any(|p| p.callback_name.as_deref() == Some("bag.update")));

    let g4 = client_a.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(4)], false);
    assert_eq!(g4.err, "ok");
    assert_catalog_valid("activityStarPlayOpen.receiveGift", &[Value::Int(4)], &g4);

    for dup_id in [1, 4] {
        assert_eq!(
            client_a.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(dup_id)], false).err,
            "already_claimed"
        );
    }

    let post_star_user = client_a.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(post_star_user.get_field("gold").and_then(Value::as_i64), Some(pre_star_gold + 188 + 588));
    assert_eq!(parse_copper(&post_star_user) as i64, pre_star_copper + 50_000 + 200_000);
    let post_star_bag = client_a.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(sum_bag_template_count(&post_star_bag, "item", 10_010), pre_10010 + 20);
    assert_eq!(sum_bag_template_count(&post_star_bag, "item", 22_202), pre_22202 + 3);
    assert_eq!(sum_bag_template_count(&post_star_bag, "soul", 50_406), pre_50406 + 35);

    // === Fresh TCP Reconnect + Cold WAL Server Restart Verification ===
    drop(client_a);
    drop(client_b);
    let (mut reconn_client, _, _) =
        login_and_enter(http_addr, tcp_addr, "issue3_player_alpha", 1, "ChiếnThầnA6", Some(uid_a));
    let reconn_star = reconn_client.call_rpc("activityStarPlayOpen.getInfo", vec![], false);
    assert_eq!(reconn_star.err, "ok");
    assert_catalog_valid("activityStarPlayOpen.getInfo", &[], &reconn_star);
    assert_eq!(reconn_star.ret.get_field("1"), Some(&Value::Bool(true)));
    assert_eq!(reconn_star.ret.get_field("4"), Some(&Value::Bool(true)));
    assert!(reconn_star.ret.get_field("2").is_none());
    drop(reconn_client);

    server.shutdown();
    let server2 = RunningServer::start(cfg).expect("cold restart RunningServer");
    let (mut cold_client, _, _) = login_and_enter(
        server2.http_addr,
        server2.tcp_addr,
        "issue3_player_alpha",
        1,
        "ChiếnThầnA6",
        Some(uid_a),
    );
    let cold_user = cold_client.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(cold_user.get_field("execution").and_then(Value::as_i64), Some(pre_exec - 30));
    assert_eq!(
        cold_user.get_field("level").and_then(Value::as_i64),
        Some(i64::from(expected_lv))
    );
    assert_eq!(
        cold_user.get_field("exp").and_then(Value::as_i64),
        Some(expected_exp as i64)
    );
    assert_eq!(cold_user.get_field("gold").and_then(Value::as_i64), Some(pre_star_gold + 188 + 588));

    let cold_copy_list = cold_client.call_rpc("copy.getList", vec![Value::Int(1)], false).ret;
    let cold_c1001 = cold_copy_list.get_field("copyData").and_then(|cd| cd.get_field("1001")).unwrap();
    assert_eq!(cold_c1001.get_field("star").and_then(Value::as_i64), Some(15));
    assert_eq!(cold_c1001.get_field("pass_strongh").and_then(Value::as_i64), Some(5));
    assert_eq!(cold_c1001.get_field("prize").and_then(Value::as_i64), Some(1));
    assert!(cold_copy_list.get_field("copyData").and_then(|cd| cd.get_field("1002")).is_some());
    let cold_copy_chap = cold_client.call_rpc("copy.getCopy", vec![Value::Int(1001)], false).ret;
    assert_eq!(
        cold_copy_chap.get_field("va_copy").and_then(|vc| vc.get_field("100106")).and_then(|s| s.get_field("normal_star")).and_then(Value::as_i64),
        Some(3)
    );

    let cold_star = cold_client.call_rpc("activityStarPlayOpen.getInfo", vec![], false);
    assert_eq!(cold_star.err, "ok");
    assert_eq!(cold_star.ret.get_field("1"), Some(&Value::Bool(true)));
    assert_eq!(cold_star.ret.get_field("4"), Some(&Value::Bool(true)));
    assert_eq!(
        cold_client.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(1)], false).err,
        "already_claimed"
    );
    assert_eq!(
        cold_client.call_rpc("activityStarPlayOpen.receiveGift", vec![Value::Int(5)], false).err,
        "level_not_enough"
    );
    let cold_bag = cold_client.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(sum_bag_template_count(&cold_bag, "item", 17_002), pre_17002 + 5);
    assert_eq!(sum_bag_template_count(&cold_bag, "item", 10_010), pre_10010 + 20);
    assert_eq!(sum_bag_template_count(&cold_bag, "soul", 50_406), pre_50406 + 35);

    drop(cold_client);
    server2.shutdown();
}

#[test]
fn cross_repo_kestrel_canvas_cpp_client_against_strict_gserver() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let relay_root = manifest_dir.parent().unwrap().parent().unwrap();
    let runner = relay_root.join("tools").join("run_kestrel_wire_test.py");
    if !runner.is_file() {
        return;
    }

    // Locate sibling kestrel-canvas checkout if present in the workspace
    let mut kestrel_dir: Option<PathBuf> = None;
    if let Ok(env_dir) = std::env::var("KESTREL_CANVAS_DIR") {
        let p = PathBuf::from(env_dir);
        if p.join("tests/test_cobalt_relay_e2e.cpp").is_file() {
            kestrel_dir = Some(p);
        }
    }
    if kestrel_dir.is_none() {
        if let Some(ws_parent) = relay_root.parent() {
            for name in ["kestrel-canvas", "repo"] {
                let cand = ws_parent.join(name);
                if cand.join("tests/test_cobalt_relay_e2e.cpp").is_file() {
                    kestrel_dir = Some(cand);
                    break;
                }
            }
        }
    }
    let Some(kdir) = kestrel_dir else {
        // Standalone cobalt-relay CI without sibling C++ repo still runs the full Rust strict E2E above
        return;
    };

    // Require python3 and g++ on POSIX when sibling C++ checkout is present
    let has_gpp = std::process::Command::new("g++")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let has_py3 = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_gpp || !has_py3 {
        return;
    }

    let gserver_exe = env!("CARGO_BIN_EXE_gserver");
    let status = std::process::Command::new("python3")
        .arg(&runner)
        .arg("--kestrel-dir")
        .arg(&kdir)
        .arg("--gserver-bin")
        .arg(gserver_exe)
        .status()
        .expect("spawn run_kestrel_wire_test.py");
    assert!(
        status.success(),
        "live kestrel-canvas C++17 client <-> cobalt-relay strict E2E test failed"
    );
}

// =============================================================================
// WAVE-2 EXHAUSTIVE MULTI-MODE, `game_TM` (`tm*`), S2C PUSH ORDERING & RESTART E2E
// =============================================================================

impl StrictWireClient {
    /// Sends an RPC with optional custom `raw_args` (e.g. Lua 0-indexed `args[0]` or `{ boxId = 1 }` map)
    /// and collects the ordered sequence of S2C envelopes (including any trailing `[tm]User.updateUser` push),
    /// returning `(ordered_envelopes, main_env_index, main_env)`.
    fn call_rpc_with_raw_ordered(
        &mut self,
        method: &str,
        args: Vec<Value>,
        raw_args: Option<Value>,
        expect_trailing_user_push: Option<&str>,
    ) -> (Vec<S2cEnvelope>, usize, S2cEnvelope) {
        let _ = self.drain_pushes();
        self.seq += 1;
        let cb_name = format!("{method}_{}", self.seq);
        let mut req = RpcRequest::new(method, args, &self.token, cb_name.clone());
        if let Some(raw) = raw_args {
            req.raw_args = Some(raw);
        }
        let wire = req.to_lcpacket_frame(false).expect("encode 24B LCPacket");
        self.stream.write_all(&wire).expect("send C2S frame");
        self.stream.flush().unwrap();

        let mut ordered: Vec<S2cEnvelope> = Vec::new();
        let mut main_idx: Option<usize> = None;
        let mut saw_trailing_user = expect_trailing_user_push.is_none();

        let mut buf = [0u8; 8192];
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while main_idx.is_none() || !saw_trailing_user {
            while let Some(frame) = self.rx.next_frame().expect("decode S2C 8B frame") {
                let batch = decode_s2c_frame_batch(&frame).expect("decode S2C batch");
                for env in batch.items {
                    if let Some(ref tok) = env.token {
                        if !tok.is_empty() && tok != "0" {
                            self.token = tok.clone();
                        }
                    }
                    let idx = ordered.len();
                    if main_idx.is_none() && env.callback_name.as_deref() == Some(cb_name.as_str()) {
                        main_idx = Some(idx);
                    } else if let Some(exp_u) = expect_trailing_user_push {
                        if main_idx.is_some() && env.callback_name.as_deref() == Some(exp_u) {
                            saw_trailing_user = true;
                        }
                    }
                    ordered.push(env);
                }
            }
            if main_idx.is_some() && saw_trailing_user {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for ordered envelopes on {cb_name}: got {:?}",
                ordered
                    .iter()
                    .map(|e| e.callback_name.clone())
                    .collect::<Vec<_>>()
            );
            let _ = self
                .stream
                .set_read_timeout(Some(Duration::from_millis(250)));
            match self.stream.read(&mut buf) {
                Ok(n) if n > 0 => self.rx.feed(&buf[..n]),
                _ => {
                    if main_idx.is_some() {
                        break;
                    }
                }
            }
        }
        let _ = self.stream.set_read_timeout(Some(Duration::from_secs(2)));
        let m_idx = main_idx.expect("main RPC response present");
        let main_env = ordered[m_idx].clone();
        (ordered, m_idx, main_env)
    }

    fn gm(&mut self, cmd: &str) {
        let env = self.call_rpc(
            "chat.sendWorld",
            vec![Value::Int(1), Value::String(cmd.to_string())],
            false,
        );
        assert_eq!(env.err, "ok", "GM command `{cmd}` failed: {env:?}");
    }
}

fn find_bag_entry_by_tid(bag_ret: &Value, sub_bag: &str, target_tid: i64) -> Option<(i32, i64)> {
    let Value::Object(map) = bag_ret.get_field(sub_bag)? else {
        return None;
    };
    for (gid_str, slot) in map.iter() {
        let tid = slot.get_field("item_template_id").and_then(Value::as_i64);
        if tid == Some(target_tid) {
            let gid: i32 = gid_str.parse().ok()?;
            let item_id = slot.get_field("item_id").and_then(Value::as_i64).unwrap_or(0);
            return Some((gid, item_id));
        }
    }
    None
}

fn pick_first_shop_offer(shop_ret: &Value) -> (String, i32, i32) {
    let gk = match shop_ret.get_field("goods_key") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Int(n)) => n.to_string(),
        Some(Value::Double(f)) => (*f as i64).to_string(),
        _ => "0".to_string(),
    };
    let Value::Object(gl) = shop_ret.get_field("goods_list").expect("goods_list map") else {
        panic!("expected goods_list object");
    };
    let (_, first) = gl.iter().next().expect("non-empty goods_list");
    let idx = first.get_field("idx").and_then(Value::as_i64).unwrap_or(1) as i32;
    let id = first.get_field("id").and_then(Value::as_i64).unwrap_or(idx as i64) as i32;
    (gk, idx, id)
}


fn wave2_login_and_enter(
    http_addr: SocketAddr,
    tcp_addr: SocketAddr,
    device_id: &str,
    utid: i32,
    uname: &str,
    existing_uid: Option<u64>,
) -> (StrictWireClient, u64, String) {
    let ticket = strict_auth_guest(http_addr, device_id);
    let pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(tcp_addr);
    let env_login = client.call_rpc(
        "user.login",
        vec![
            ticket.login_map(),
            Value::String(ticket.uuid.clone()),
            Value::String("1.0.1194".into()),
        ],
        false,
    );
    assert_eq!(env_login.err, "ok");

    let uid = if let Some(u) = existing_uid {
        u
    } else {
        let cr = client.call_rpc(
            "user.createUser",
            vec![Value::Int(utid), Value::String(uname.to_string())],
            false,
        );
        assert_eq!(cr.err, "ok");
        client
            .call_rpc("user.getUserBeforLogin", vec![], false)
            .ret
            .get_field("uid")
            .and_then(Value::as_i64)
            .unwrap() as u64
    };
    let ul = client.call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false);
    assert_eq!(ul.err, "ok");
    (client, uid, pid)
}

#[test]
fn wave2_raffle_shops_vip_and_s2c_ordering_e2e() {
    let tmp = TempDirGuard::new("w2_raffle_shops");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg).expect("start strict server");

    let (mut client, uid, _) = wave2_login_and_enter(
        server.http_addr,
        server.tcp_addr,
        "w2_raffle_alpha",
        1,
        "TriệuTửLongW2",
        None,
    );
    assert!(uid > 0);

    // Fund player generously via GM commands for exhaustive raffle & shop testing
    for cmd in [
        "/level 85",
        "/vip 12",
        "/gold 500000",
        "/silver 20000000",
        "/item 16011 15",
        "/item 16012 40",
        "/item 16013 40",
        "/item 19009 20",
        "/item 19056 20",
        "/item 19144 60",
        "/item 19074 110",
        "/item 19207 20",
        "/item 16001 20",
    ] {
        client.gm(cmd);
    }
    let _ = client.drain_pushes();

    // =========================================================================
    // 1. B-09 & B-12 S2C Envelope Ordering + Tavern Raffle (`raffle.*` & `tmRaffle.*`)
    // =========================================================================
    let r_info0 = client.call_rpc("raffle.getInfo", vec![], false);
    assert_eq!(r_info0.err, "ok");

    // 10-pull on Divine pool (`2`) -> `re.hero.new` / `bag.update` MUST arrive BEFORE `main_env`,
    // and `user.updateUser` MUST arrive AFTER `main_env` with numeric `copper`!
    let (envs_10, m_idx_10, main_10) = client.call_rpc_with_raw_ordered(
        "raffle.multiRaffle",
        vec![Value::Int(2)],
        None,
        Some("user.updateUser"),
    );
    assert_eq!(main_10.err, "ok");
    let Value::Array { dense: rw10, .. } = main_10.ret.get_field("reward").expect("reward array")
    else {
        panic!("expected reward array on raffle.multiRaffle");
    };
    assert_eq!(rw10.len(), 10);

    let mut saw_pre_state_push = false;
    let mut saw_post_user_push = false;
    for (idx, env) in envs_10.iter().enumerate() {
        match env.callback_name.as_deref() {
            Some("re.hero.new") | Some("bag.update") => {
                assert!(
                    idx < m_idx_10,
                    "B-09: state push {:?} at {idx} must precede main_env at {m_idx_10}",
                    env.callback_name
                );
                saw_pre_state_push = true;
            }
            Some("user.updateUser") => {
                assert!(
                    idx > m_idx_10,
                    "B-12: user.updateUser at {idx} must follow main_env at {m_idx_10}"
                );
                assert!(
                    matches!(
                        env.ret.get_field("copper"),
                        Some(Value::Int(_) | Value::Double(_))
                    ),
                    "user.updateUser copper must be numeric, got {:?}",
                    env.ret.get_field("copper")
                );
                saw_post_user_push = true;
            }
            _ => {}
        }
    }
    assert!(saw_pre_state_push, "multiRaffle must emit pre-callback state push");
    assert!(saw_post_user_push, "multiRaffle must emit post-callback user.updateUser");

    // `tmRaffle.multiRaffle` -> emits `re.tmHero.new` / `tmBag.update` BEFORE and `tmUser.updateUser` AFTER!
    let (tm_envs, tm_midx, tm_main) = client.call_rpc_with_raw_ordered(
        "tmRaffle.multiRaffle",
        vec![Value::Int(2)],
        None,
        Some("tmUser.updateUser"),
    );
    assert_eq!(tm_main.err, "ok");
    for (idx, env) in tm_envs.iter().enumerate() {
        match env.callback_name.as_deref() {
            Some("re.tmHero.new") | Some("tmBag.update") => assert!(idx < tm_midx),
            Some("tmUser.updateUser") => assert!(idx > tm_midx),
            _ => {}
        }
    }

    // `raffle.singleRaffle` (`[2]`), `raffle.autoRaffle` (multi-pull up to 10 warrior tokens `16011`),
    // `raffle.buyToken` (`5` Gold -> `5` `16013`), `raffle.raffleHot` (`pos = 0`), `raffle.refreshHotByHand`,
    // `raffle.raffleRed` (`pos = 0`), `recruitment.*`, `chat.getLastMainPop`
    assert_eq!(
        client.call_rpc("raffle.singleRaffle", vec![Value::Int(2)], false).err,
        "ok"
    );
    let auto_r = client.call_rpc("raffle.autoRaffle", vec![], false);
    assert_eq!(auto_r.err, "ok");
    if let Some(Value::Array { dense: arw, .. }) = auto_r.ret.get_field("reward") {
        assert_eq!(arw.len(), 5, "autoRaffle must pull all 5 daily free warrior draws at once");
    }

    let pre_buy_tok_gold = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    let buy_tok = client.call_rpc("raffle.buyToken", vec![Value::Int(5)], false);
    assert_eq!(buy_tok.err, "ok");
    let post_buy_tok_gold = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        pre_buy_tok_gold - post_buy_tok_gold,
        5,
        "raffle.buyToken(5) must cost 5 Gold (1 Gold = 1 Recruit Seal 16013)"
    );

    // Hot & Red limit pools with 0-based `pos = 0` (`RaffleProxy.lua`)
    assert_eq!(
        client
            .call_rpc("raffle.raffleHot", vec![Value::Int(0), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("raffle.refreshHotByHand", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("raffle.raffleRed", vec![Value::Int(0), Value::Int(1)], false)
            .err,
        "ok"
    );

    // Accumulate enough Divine luck to claim `raffle.receiveLuckHeroGift` (`500` plain Int)
    for _ in 0..3 {
        assert_eq!(
            client.call_rpc("raffle.multiRaffle", vec![Value::Int(2)], false).err,
            "ok"
        );
    }
    let luck_claim = client.call_rpc(
        "raffle.receiveLuckHeroGift",
        vec![Value::Int(500), Value::Int(0)],
        false,
    );
    assert_eq!(luck_claim.err, "ok");

    assert_eq!(client.call_rpc("recruitment.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("recruitment.receiveActiveReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    let pop = client.call_rpc("chat.getLastMainPop", vec![], false);
    assert_eq!(pop.err, "ok");

    // =========================================================================
    // 2. All Secondary Raffles (incl. `{ boxId = 1 }` named map arg!)
    // =========================================================================
    assert_eq!(client.call_rpc("godarmRaffle.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("godarmRaffle.singleRaffle", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmGodarmRaffle.multiRaffle", vec![], false).err,
        "ok"
    );

    assert_eq!(client.call_rpc("heroLegendRaffle.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("heroLegendRaffle.buyToken", vec![Value::Int(2000)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmHeroLegendRaffle.raffle", vec![Value::Int(5)], false)
            .err,
        "ok"
    );

    assert_eq!(
        client.call_rpc("activitySoulStoneRecruit.getInfo", vec![], false).err,
        "ok"
    );
    for _ in 0..5 {
        assert_eq!(
            client
                .call_rpc(
                    "activitySoulStoneRecruit.raffle",
                    vec![Value::Int(1), Value::Bool(true)],
                    false,
                )
                .err,
            "ok"
        );
    }
    // Named map argument `{ boxId = 1 }` on `activitySoulStoneRecruit.openBox` (`score >= 50`)!
    let (_, _, ss_box) = client.call_rpc_with_raw_ordered(
        "activitySoulStoneRecruit.openBox",
        vec![],
        Some(Value::map([("boxId", Value::Int(1))])),
        None,
    );
    assert_eq!(ss_box.err, "ok", "openBox with {{boxId=1}} failed: {ss_box:?}");

    assert_eq!(
        client.call_rpc("activityFamousRaffle.getInfo", vec![], false).err,
        "ok"
    );
    for _ in 0..10 {
        assert_eq!(
            client
                .call_rpc(
                    "activityFamousRaffle.raffle",
                    vec![Value::Int(1), Value::Int(1), Value::Bool(true)],
                    false,
                )
                .err,
            "ok"
        );
    }
    let (_, _, fam_box) = client.call_rpc_with_raw_ordered(
        "activityFamousRaffle.openBox",
        vec![],
        Some(Value::map([("boxId", Value::Int(1))])),
        None,
    );
    assert_eq!(fam_box.err, "ok");

    assert_eq!(
        client.call_rpc("activityTopAnimalRecruit.getInfo", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmActivityTopAnimalRecruit.raffle",
                vec![Value::Int(1), Value::Bool(false)],
                false,
            )
            .err,
        "ok"
    );

    assert_eq!(client.call_rpc("raffleArm.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("tmRaffleArm.raffle", vec![Value::Int(1)], false).err,
        "ok"
    );

    // =========================================================================
    // 3. `tmUser.buyCopper` 1-based Dense Array + VIP-0 Gift + Stamina/Execution
    // =========================================================================
    let (bc_envs, bc_midx, bc_main) = client.call_rpc_with_raw_ordered(
        "tmUser.buyCopper",
        vec![Value::Int(3)],
        None,
        Some("tmUser.updateUser"),
    );
    assert_eq!(bc_main.err, "ok");
    let Value::Array {
        dense: bc_rows,
        assoc: bc_assoc,
    } = &bc_main.ret
    else {
        panic!("BuyCoinPanel.lua:187 requires 1-based dense array, got {:?}", bc_main.ret);
    };
    assert!(bc_assoc.is_empty(), "buyCopper array must be purely dense");
    assert_eq!(bc_rows.len(), 3);
    for row in bc_rows {
        let Value::Array { dense: pair, .. } = row else {
            panic!("each buyCopper entry must be [mult, silver]");
        };
        assert_eq!(pair.len(), 2);
        assert!(pair[1].as_i64().unwrap_or(0) >= 100_000);
    }
    assert!(
        bc_envs
            .iter()
            .position(|e| e.callback_name.as_deref() == Some("tmUser.updateUser"))
            .unwrap()
            > bc_midx
    );

    // VIP-0 gift (`args = [0]`) returning `"ok"` (`VipProxy.lua`)!
    let vip0 = client.call_rpc("user.buyVipGift", vec![Value::Int(0)], false);
    assert_eq!(vip0.err, "ok");
    assert_eq!(vip0.ret.as_str(), Some("ok"));
    assert_eq!(
        client.call_rpc("user.buyVipGift", vec![Value::Int(0)], false).err,
        "vip_gift_already_bought"
    );
    let vip_info = client.call_rpc("tmUser.getVipGiftInfo", vec![], false);
    assert_eq!(vip_info.err, "ok");

    assert_eq!(
        client.call_rpc("tmUser.buyExecution", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmUser.buyStamina", vec![Value::Int(1)], false).err,
        "ok"
    );

    // =========================================================================
    // 4. All Shops & Extended Currencies (`GoldShop 8`, `MysteryShop 12`, `ArenaShop 2`,
    //    `SoulShop 3`, `TowerShop 7`, `AwakeShop 10`, `Trader`, `BabelShop`, `ActivityShop`)
    // =========================================================================
    // 4a. GoldShop (`8`) stepped pricing
    let gs_info = client.call_rpc("shop.getInfo", vec![Value::Int(8)], false);
    assert_eq!(gs_info.err, "ok");
    let (gs_gk, gs_idx, gs_id) = pick_first_shop_offer(&gs_info.ret);
    let g_before_1 = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(8),
                    Value::String(gs_gk.clone()),
                    Value::Int(gs_idx),
                    Value::Int(gs_id),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );
    let g_after_1 = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(8),
                    Value::String(gs_gk),
                    Value::Int(gs_idx),
                    Value::Int(gs_id),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );
    let g_after_2 = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    let cost_1 = g_before_1 - g_after_1;
    let cost_2 = g_after_1 - g_after_2;
    assert!(
        cost_1 > 0 && cost_2 >= cost_1,
        "GoldShop stepped price must be positive and non-decreasing ({cost_1} -> {cost_2})"
    );

    // 4b. MysteryShop (`12`) + `shop.refresh` + `shop.multiRefresh` + `SoulShop` (`3`)
    let mys_info = client.call_rpc("shop.getInfo", vec![Value::Int(12)], false);
    assert_eq!(mys_info.err, "ok");
    assert_eq!(
        client.call_rpc("shop.refresh", vec![Value::Int(12)], false).err,
        "ok"
    );
    let mys_multi = client.call_rpc("shop.multiRefresh", vec![Value::Int(12)], false);
    assert_eq!(mys_multi.err, "ok");
    let (mys_gk, mys_idx, mys_id) = pick_first_shop_offer(&mys_multi.ret);
    // Ensure enough `hero_soul` via SoulShop/raffle or stage before buying if currency is soul
    let soul_info = client.call_rpc("shop.getInfo", vec![Value::Int(3)], false);
    let (s_gk, s_idx, s_id) = pick_first_shop_offer(&soul_info.ret);
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(3),
                    Value::String(s_gk),
                    Value::Int(s_idx),
                    Value::Int(s_id),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );
    let _ = (mys_gk, mys_idx, mys_id);

    // 4c. Earn `arena_coin` via Arena sweep, then spend in `ArenaShop` (`2`) and verify exact sync!
    assert_eq!(client.call_rpc("arena.enterArena", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("arena.sweep", vec![Value::Int(1), Value::Int(5)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("arena.fetchReward", vec![], false).err, "ok");
    let arena_coin_before = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("arena_coin")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    assert!(arena_coin_before >= 200, "expected arena_coin >= 200, got {arena_coin_before}");
    let ar_shop = client.call_rpc("shop.getInfo", vec![Value::Int(2)], false);
    let ar_gk = ar_shop.ret.get_field("goods_key").and_then(Value::as_i64).unwrap_or(0).to_string();
    // Slot idx=7 (`id=7`) costs `200` `arena_coin`
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(2),
                    Value::String(ar_gk),
                    Value::Int(7),
                    Value::Int(7),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );
    let arena_coin_after = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("arena_coin")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    assert_eq!(
        arena_coin_before - arena_coin_after,
        200,
        "spent arena_coin must sync back to PlayerStore without .max() resurrection"
    );

    // 4d. Earn `tower_num` via `dota.pass`, then spend in `tmShop` (`TowerShop = 7`)!
    assert_eq!(client.call_rpc("dota.attack", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("dota.pass", vec![Value::Int(1), Value::Bool(true)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("dota.openBox", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("dota.reset", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("dota.sweep", vec![], false).err, "ok");
    let tw_shop = client.call_rpc("shop.getInfo", vec![Value::Int(7)], false);
    assert_eq!(tw_shop.err, "ok");
    let (tw_gk, tw_idx, tw_id) = pick_first_shop_offer(&tw_shop.ret);
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(7),
                    Value::String(tw_gk),
                    Value::Int(tw_idx),
                    Value::Int(tw_id),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );
    let tm_gs = client.call_rpc("tmShop.getInfo", vec![Value::Int(8)], false);
    assert_eq!(tm_gs.err, "ok");
    let (tm_gk, tm_idx, tm_id) = pick_first_shop_offer(&tm_gs.ret);
    assert_eq!(
        client
            .call_rpc(
                "tmShop.buy",
                vec![
                    Value::Int(8),
                    Value::String(tm_gk),
                    Value::Int(tm_idx),
                    Value::Int(tm_id),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );

    // 4e. AwakeShop (`10` — real IDs `>= 365`, offer 1 `id=365` costs `162` Gold!)
    let aw_shop = client.call_rpc("shop.getInfo", vec![Value::Int(10)], false);
    assert_eq!(aw_shop.err, "ok");
    let (aw_gk, aw_idx, aw_id) = pick_first_shop_offer(&aw_shop.ret);
    assert!(aw_id >= 365, "AwakeShop offer IDs must start at 365, got {aw_id}");
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(10),
                    Value::String(aw_gk),
                    Value::Int(aw_idx),
                    Value::Int(aw_id),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );

    // 4f. TraderShop (`timeMachineTrader.*`), BabelTowerShop, LimitShop, WeekendShop, ScoreShop
    assert_eq!(client.call_rpc("timeMachineTrader.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("traderShop.buyFreeGift", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("traderShop.recvFundReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("babeltowerShop.getShopInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("limitShop.getInfo", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("limitShop.buy", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("weekendShop.buy", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("scoreShop.buy", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );

    // Verify strict-RPC town/barrage/friend/carnival probes return err="ok" with expected shapes
    for m in [
        "newYearGift.enter",
        "newYearGift.leave",
        "newYearGift.getInfo",
        "friendEnergy.getReceiveEnergyList",
        "friend.getRequestFriendList",
        "friend.getRecommendFriendList",
        "opencarnivaltwo.getOpenAchieve",
        "opencarnivalthree.getOpenAchieve",
    ] {
        let resp = client.call_rpc(m, vec![], false);
        assert_eq!(resp.err, "ok", "strict-rpc rejected {m}: err={}", resp.err);
    }

    drop(client);
    server.shutdown();
}

#[test]
fn wave2_bag_sell_use_openbox_furnace_compose_squad_hero_forge_tm_e2e() {
    let tmp = TempDirGuard::new("w2_player_tm");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg).expect("start strict server");

    let (mut client, uid, _) = wave2_login_and_enter(
        server.http_addr,
        server.tcp_addr,
        "w2_player_beta",
        1,
        "QuanVũW2TM",
        None,
    );

    for cmd in [
        "/level 90",
        "/vip 12",
        "/gold 500000",
        "/silver 50000000",
        "/item 10028 10",
        "/item 33001 5",
        "/item 30011 5",
        "/item 33003 5",
        "/item 3113002 40",
        "/item 3220021 2",
        "/item 3220022 2",
        "/item 3220023 2",
        "/item 3200105 20",
        "/item 3304001 40",
        "/item 3500401 80",
        "/item 3430001 80",
        "/item 3601001 50",
        "/item 5500001 50",
        "/item 1000101 6",
        "/item 10001 5",
        "/item 701001 2",
        "/item 50406 80",
        "/item 200101 1",
        "/item 200102 1",
        "/item 1400001 1",
        "/item 182003 1",
        "/item 10010 500",
        "/item 10014 50",
        "/item 10015 50",
        "/item 10016 50",
        "/item 10017 20",
        "/item 10018 20",
        "/hero 406",
        "/hero 406",
        "/hero 426",
    ] {
        client.gm(cmd);
    }
    let _ = client.drain_pushes();

    // =========================================================================
    // 1. 0-Indexed Lua `args[0]` Selling + Refinery Selling (`tmBag.sellItems`, `tmRefinery.*`)
    // =========================================================================
    let bag0 = client.call_rpc("tmBag.bagInfo", vec![], false).ret;
    let (gid_16012, iid_16012) =
        find_bag_entry_by_tid(&bag0, "item", 16_012).expect("starter 16012");
    let (gid_22102, iid_22102) =
        find_bag_entry_by_tid(&bag0, "item", 22_102).expect("starter 22102");

    // `tmBag.sellItems` with authentic Lua 0-indexed nested table:
    // `args = { [0] = { [0] = gid, [1] = item_id, [2] = 3 } }`
    let sell_inner = Value::Array {
        dense: vec![Value::Int(iid_16012 as i32), Value::Int(3)],
        assoc: vec![("0".to_string(), Value::Int(gid_16012))],
    };
    let sell_outer = Value::Array {
        dense: vec![],
        assoc: vec![("0".to_string(), sell_inner)],
    };
    let (sell_envs, sell_midx, sell_main) = client.call_rpc_with_raw_ordered(
        "tmBag.sellItems",
        vec![],
        Some(sell_outer),
        Some("tmUser.updateUser"),
    );
    assert_eq!(sell_main.err, "ok");
    assert_eq!(sell_main.ret.as_str(), Some("ok"));
    assert!(
        sell_envs
            .iter()
            .position(|e| e.callback_name.as_deref() == Some("tmBag.update"))
            .unwrap()
            < sell_midx
    );

    // `tmRefinery.refineryFragment`, `tmRefinery.refinerySoul`, `tmRefinery.refineryHeroLegend`
    let (frag_gid, _) = find_bag_entry_by_tid(&bag0, "fragment", 3_113_001).expect("starter armFrag");
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryFragment",
                vec![Value::dense_array(vec![Value::Int(frag_gid)])],
                false,
            )
            .err,
        "ok"
    );
    let (soul_gid, _) = find_bag_entry_by_tid(&bag0, "soul", 50_406).expect("50406 soul");
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refinerySoul",
                vec![Value::dense_array(vec![Value::Int(soul_gid)])],
                false,
            )
            .err,
        "ok"
    );
    let (hl_gid, _) = find_bag_entry_by_tid(&bag0, "hero_legend", 701_001).expect("701001 heroLegend");
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryHeroLegend",
                vec![Value::dense_array(vec![Value::Int(hl_gid)])],
                false,
            )
            .err,
        "ok"
    );

    // =========================================================================
    // 2. 0-Indexed `tmExchange.useItemInBag`, `useItemInBagByTpl`, `openRandgiftBox*` & Bag Expansion
    // =========================================================================
    // Lua 0-indexed `args[0] = gid, args[1] = item_id, args[2] = 2`!
    let use_raw = Value::Array {
        dense: vec![Value::Int(iid_22102 as i32), Value::Int(2)],
        assoc: vec![("0".to_string(), Value::Int(gid_22102))],
    };
    let (_, _, use_env) = client.call_rpc_with_raw_ordered(
        "tmExchange.useItemInBag",
        vec![],
        Some(use_raw),
        Some("tmUser.updateUser"),
    );
    assert_eq!(use_env.err, "ok");
    assert_eq!(
        use_env.ret.get_field("execution").and_then(Value::as_i64),
        Some(50)
    );

    assert_eq!(
        client
            .call_rpc(
                "tmExchange.useItemInBagByTpl",
                vec![Value::Int(22_202), Value::Int(2)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmExchange.getOpenBoxInfo", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.openRandgiftBoxByKey",
                vec![Value::Int(33_001), Value::Int(2)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.openRandgiftBoxByGold",
                vec![Value::Int(33_003), Value::Int(2)],
                false,
            )
            .err,
        "ok"
    );

    // Bag expansion (`tmBag.openGridByGold`, `tmBag.openGridByItem`, `tmUser.openHeroGrid`)
    assert_eq!(
        client
            .call_rpc(
                "tmBag.openGridByGold",
                vec![Value::Int(2), Value::String("arm".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmBag.openGridByItem",
                vec![Value::Int(2), Value::String("treasure".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmUser.openHeroGrid", vec![Value::Int(1)], false)
            .err,
        "ok"
    );

    // =========================================================================
    // 3. Synthesis (`tmExchange.compose*`, `quickCompose*` & `emExchange.composeTreasure`)
    // =========================================================================
    let (ch_envs, ch_midx, ch_main) = client.call_rpc_with_raw_ordered(
        "tmExchange.composeHero",
        vec![Value::Int(50_101), Value::Int(1)],
        None,
        Some("tmUser.updateUser"),
    );
    assert_eq!(ch_main.err, "ok");
    let composed_hid = ch_main.ret.get_field("hid").and_then(Value::as_i64).unwrap();
    assert!(
        ch_envs
            .iter()
            .position(|e| e.callback_name.as_deref() == Some("re.tmHero.new"))
            .unwrap()
            < ch_midx
    );

    // Equipment compose (`3_113_002` x20 -> `113_002`) + `quickComposeArm` (remaining x20 -> `113_002`)
    let c_arm1 = client.call_rpc(
        "tmExchange.composeArm",
        vec![Value::Int(3_113_002), Value::Int(1)],
        false,
    );
    assert_eq!(c_arm1.err, "ok");
    assert_eq!(
        client.call_rpc("tmExchange.quickComposeArm", vec![], false).err,
        "ok"
    );

    // Client typo `emExchange.composeTreasure` (`3_220_021..=3_220_023` -> `182_002`) + `oneKeycomposeTreasure` + `composeTreasureByFragment`
    let em_tr = client.call_rpc(
        "emExchange.composeTreasure",
        vec![Value::Int(182_002), Value::Int(1)],
        false,
    );
    assert_eq!(em_tr.err, "ok", "emExchange.composeTreasure failed: {em_tr:?}");
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.oneKeycomposeTreasure",
                vec![Value::Int(182_002)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composeTreasureByFragment",
                vec![Value::Int(3_200_105), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );

    // Awake (`x2`), GodArm (`x2`), Pet (`x2`), GodAnimal, TopAnimal, Gem, Normal
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composeAwake",
                vec![Value::Int(3_304_001), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmExchange.quickComposeAwake", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composeGodArm",
                vec![Value::Int(3_500_401), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmExchange.quickComposeGodArm", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composePet",
                vec![Value::Int(3_430_001), Value::Int(2)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composeGodAnimal",
                vec![Value::Int(3_601_001), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composeTopAnimal",
                vec![Value::Int(5_500_001), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composeGem",
                vec![Value::Int(1_000_101), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmExchange.quickComposeGem", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmExchange.composeNormal",
                vec![Value::Int(10_001), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );

    // =========================================================================
    // 4. Squad, Battle Grid (`{"2","3","5","6","8","9"}`), Slot Gear & Spirit (`tmFormation.*`)
    // =========================================================================
    let f_get = client.call_rpc("tmFormation.get", vec![], false);
    assert_eq!(f_get.err, "ok");
    let grid_val = f_get.ret.get_field("formation").unwrap_or(&f_get.ret);
    let Value::Object(f_cells) = grid_val else {
        panic!("expected 6-cell battle grid map from tmFormation.get, got {:?}", f_get.ret);
    };
    let valid_cells = ["2", "3", "5", "6", "8", "9"];
    assert!((1..=6).contains(&f_cells.iter().count()));
    for (k, _) in f_cells.iter() {
        assert!(
            valid_cells.contains(&k),
            "tmFormation.get emitted illegal grid cell key `{k}`"
        );
    }

    // Locate bench heroes `406` (two copies) and `426`
    let all_h = client.call_rpc("tmHero.getAllHeroes", vec![], false).ret;
    let mut hids_406 = Vec::new();
    let mut hid_426 = 0i64;
    if let Value::Object(hm) = &all_h {
        for (_, hv) in hm.iter() {
            let htid = hv.get_field("htid").and_then(Value::as_i64).unwrap_or(0);
            let hid = hv.get_field("hid").and_then(Value::as_i64).unwrap_or(0);
            if htid == 406 {
                hids_406.push(hid);
            } else if htid == 426 {
                hid_426 = hid;
            }
        }
    }
    assert!(hids_406.len() >= 2 && hid_426 > 0);
    let main_406 = hids_406[0] as i32;
    let sac_406 = hids_406[1] as i32;

    assert_eq!(
        client
            .call_rpc(
                "tmFormation.setHeroToPosition",
                vec![Value::Int(composed_hid as i32), Value::Int(2)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmFormation.setHeroToPosition",
                vec![Value::Int(main_406), Value::Int(3)],
                false,
            )
            .err,
        "ok"
    );
    // If GM `/hero 426` auto-deployed `hid_426` into squad `position`, unset it first before placing in Partner!
    if let Value::Array { dense: sq_slots, .. } =
        client.call_rpc("tmFormation.getHeroes", vec![], false).ret
    {
        for (idx, v) in sq_slots.iter().enumerate() {
            if v.as_i64() == Some(hid_426) {
                let unset_res = client.call_rpc(
                    "tmFormation.unsetHeroFromPosition",
                    vec![Value::Int((idx + 1) as i32)],
                    false,
                );
                assert_eq!(unset_res.err, "ok");
                assert_eq!(unset_res.ret, Value::Bool(true));
            }
        }
    }
    assert_eq!(
        client
            .call_rpc("tmFormation.openPartner", vec![Value::Int(7)], false)
            .err,
        "ok"
    );
    let set_partner_res = client.call_rpc(
        "tmFormation.setPartner",
        vec![Value::Int(7), Value::Int(hid_426 as i32)],
        false,
    );
    assert_eq!(set_partner_res.err, "ok");
    assert_eq!(set_partner_res.ret, Value::Bool(true));
    assert_eq!(
        client.call_rpc("tmFormation.unsetMultiPartner", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.openBuddy", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmFormation.setBuddy",
                vec![Value::Int(1), Value::Int(hid_426 as i32)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.buddyLvUp", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.rebornBuddy", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.activateMorePower", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.morePowerAutoLvUp", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmFormation.getOtherPositionInfo",
                vec![Value::Int(uid as i32)],
                false,
            )
            .err,
        "ok"
    );

    // Equip Arm, Treasure, GodAnimal, TopAnimal, and Spirit onto Squad Slot 1/2
    let bag1 = client.call_rpc("tmBag.bagInfo", vec![], false).ret;
    let (gid_weap, iid_weap) = find_bag_entry_by_tid(&bag1, "arm", 112_001).expect("starter weapon");
    let (_, iid_treas) = find_bag_entry_by_tid(&bag1, "treasure", 182_001).expect("starter treasure");
    let (_, iid_mat_treas) =
        find_bag_entry_by_tid(&bag1, "treasure", 182_003).expect("material treasure");
    let (_, iid_ga) = find_bag_entry_by_tid(&bag1, "god_animal", 601_001).expect("600101 godAnimal");
    let (_, iid_ta) = find_bag_entry_by_tid(&bag1, "top_animal", 5_400_001).expect("5400101 topAnimal");
    let (_, iid_sp1) = find_bag_entry_by_tid(&bag1, "spirit", 200_101).expect("200101 spirit");

    assert_eq!(
        client
            .call_rpc(
                "tmFormation.addArming",
                vec![Value::Int(1), Value::Int(1), Value::Int(gid_weap)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmHero.addMultiArming",
                vec![
                    Value::Int(1),
                    Value::map([("5", Value::Int(iid_treas as i32))]),
                ],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmFormation.transferArming",
                vec![Value::Int(1), Value::Int(2), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmFormation.addGodAnimal",
                vec![Value::Int(1), Value::Int(iid_ga as i32)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.removeGodAnimal", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmFormation.addTopAnimal",
                vec![Value::Int(1), Value::Int(iid_ta as i32)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.removeTopAnimal", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "spirit.addSpirit",
                vec![Value::Int(1), Value::Int(1), Value::Int(iid_sp1 as i32)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "spirit.transferSpirit",
                vec![Value::Int(1), Value::Int(2), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "spirit.removeSpirit",
                vec![Value::Int(2), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );

    // =========================================================================
    // 5. Hero Progression, Evolve, Star, Wash, Pill, Dress, Gold Tier & Forge
    // =========================================================================
    let lv_up = client.call_rpc(
        "tmHero.heroLevelUp",
        vec![Value::Int(main_406), Value::Int(10)],
        false,
    );
    assert_eq!(lv_up.err, "ok");
    assert!(lv_up.ret.get_field("oldLv").is_some());
    assert!(lv_up.ret.get_field("newlv").and_then(Value::as_i64).unwrap_or(0) > 1);
    assert!(lv_up.ret.get_field("itemCost").is_some());

    assert_eq!(
        client
            .call_rpc("tmHero.upgrade", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmHero.awake", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmHero.lock", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmHero.unlock", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );

    // Ensure `sac_406` is undeployed (GM `/hero 406` auto-fills open squad slots) before evolving!
    let pos_info_ev = client.call_rpc("tmFormation.getPositionInfo", vec![], false).ret;
    if let Some(pos_map) = pos_info_ev.get_field("position") {
        for slot in 2..=6 {
            let k = slot.to_string();
            if pos_map.get_field(&k).and_then(Value::as_i64) == Some(i64::from(sac_406)) {
                assert_eq!(
                    client
                        .call_rpc("tmFormation.unsetHeroFromPosition", vec![Value::Int(slot)], false)
                        .err,
                    "ok"
                );
            }
        }
    }
    // Evolve `main_406` using real 1-arg Lua contract (`{ hid }` auto-picks unlocked undeployed `sac_406`!)
    let ev = client.call_rpc(
        "tmEvolve.doEvolve",
        vec![Value::Int(main_406)],
        false,
    );
    assert_eq!(ev.err, "ok");
    assert!(ev.ret.get_field("newEvolvelv").and_then(Value::as_i64).unwrap_or(0) >= 1);

    assert_eq!(
        client
            .call_rpc("tmHerostar.levelUp", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmWash.doWash",
                vec![Value::Int(main_406), Value::Int(1), Value::Int(0)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmWash.save", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("heroPill.addPill", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmHeroPill.reborn", vec![Value::Int(main_406)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmDress.wear", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmDress.rebornDress", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    for gold_rpc in [
        "tmHeroGold.upTier",
        "tmDarkGold.upTier",
        "tmPurpleGold.upTier",
        "tmColorGold.upTier",
        "tmNirvanaGold.upTier",
        "tmGildGold.upTier",
    ] {
        assert_eq!(
            client
                .call_rpc(gold_rpc, vec![Value::Int(main_406)], false)
                .err,
            "ok"
        );
    }

    // Forge: `reinforceArm`, `autoReinforceArm` (`{ [item_id]: { level, upLevel } }`),
    // `upgradeArm`, `armWashRefresh` + `armWashApply`, `reinforceTreasure`, `upgradeTreasure`,
    // `reinforceSpirit`, `exploreSoul.explore`
    assert_eq!(
        client
            .call_rpc(
                "tmForge.reinforceArm",
                vec![Value::Int(iid_weap as i32), Value::Int(5)],
                false,
            )
            .err,
        "ok"
    );
    let auto_reinf = client.call_rpc(
        "tmForge.autoReinforceArm",
        vec![Value::Int(2)],
        false,
    );
    assert_eq!(auto_reinf.err, "ok");
    let weap_key = iid_weap.to_string();
    assert!(
        auto_reinf
            .ret
            .get_field(&weap_key)
            .and_then(|s| s.get_field("level"))
            .is_some(),
        "autoReinforceArm must return {{ [item_id]: {{ level, upLevel }} }}"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmForge.upgradeArm",
                vec![
                    Value::Int(iid_weap as i32),
                    Value::map([("10016", Value::Int(5))]),
                ],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmForge.armWashRefresh",
                vec![Value::Int(iid_weap as i32), Value::Int(0), Value::Int(0)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmForge.armWashApply", vec![Value::Int(iid_weap as i32)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmForge.reinforceTreasure",
                vec![
                    Value::Int(iid_treas as i32),
                    Value::dense_array(vec![Value::Int(iid_mat_treas as i32)]),
                ],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmForge.upgradeTreasure",
                vec![Value::Int(iid_treas as i32)],
                false,
            )
            .err,
        "ok"
    );
    // Hunt souls first (`tmExploreSoul.explore`) or decompose a fodder spirit so `spirit_coin` / fodder is earned, then reinforce `iid_sp1`!
    assert_eq!(
        client
            .call_rpc("tmExploreSoul.explore", vec![Value::Int(5)], false)
            .err,
        "ok"
    );
    let bag_sp = client.call_rpc("tmBag.bagInfo", vec![], false).ret;
    let mut fodder_sp = Vec::new();
    if let Some(Value::Object(m)) = bag_sp.get_field("spirit") {
        for (_, v) in m.iter() {
            if let Some(id) = v.get_field("item_id").and_then(Value::as_i64) {
                if id != iid_sp1 {
                    fodder_sp.push(id as i32);
                }
            }
        }
    }
    assert!(!fodder_sp.is_empty(), "tmExploreSoul.explore must grant spirit items");
    assert_eq!(
        client
            .call_rpc(
                "tmForge.reinforceSpirit",
                vec![
                    Value::Int(iid_sp1 as i32),
                    Value::dense_array(vec![Value::Int(fodder_sp[0])]),
                ],
                false,
            )
            .err,
        "ok"
    );

    // =========================================================================
    // 6. Furnace Decompose & Reborn (`tmRefinery.refinery*`, `reborn*`, `resolveSpirit`, `soulSkill.refinery`)
    //    including currency loop (`refineryAwake -> AwakeArmCoin -> upgradeAwake`,
    //    `refineryGodArm -> GodarmCoin -> godArmUpgrade`)!
    // =========================================================================
    // Unequip weapon & treasure first so we can test reborn/decompose cleanly
    assert_eq!(
        client
            .call_rpc("tmFormation.removeArming", vec![Value::Int(2), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmFormation.removeArming", vec![Value::Int(1), Value::Int(5)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmFormation.unsetHeroFromPosition",
                vec![Value::Int(3)],
                false,
            )
            .err,
        "ok"
    );

    let bag2 = client.call_rpc("tmBag.bagInfo", vec![], false).ret;
    // Collect two Awake (`304_001`), two GodArm (`500_401`), two Pet (`430_001`), crafted Arm (`113_002`),
    // crafted Treasure (`182_002`), Spirit (`200_102`), SoulSkill (`1_400_001`)
    let collect_iids = |sub: &str, tid: i64| -> Vec<i32> {
        let mut out = Vec::new();
        if let Some(Value::Object(m)) = bag2.get_field(sub) {
            for (_, v) in m.iter() {
                if v.get_field("item_template_id").and_then(Value::as_i64) == Some(tid) {
                    if let Some(id) = v.get_field("item_id").and_then(Value::as_i64) {
                        out.push(id as i32);
                    }
                }
            }
        }
        out
    };
    let awake_ids = collect_iids("awake", 304_001);
    let godarm_ids = collect_iids("god_arm", 500_401);
    let pet_ids = collect_iids("pet", 430_001);
    let arm_113002 = collect_iids("arm", 113_002);
    let tr_182002 = collect_iids("treasure", 182_002);
    let sp_200102 = collect_iids("spirit", 200_102);
    let ss_1400101 = collect_iids("soul_skill", 1_400_001);

    // Decompose first Awake (`304_001`) & first GodArm (`500_401`) -> grants `AwakeArmCoin` & `GodarmCoin`,
    // then upgrade the second Awake & second GodArm, then Reborn them!
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryAwake",
                vec![Value::dense_array(vec![Value::Int(awake_ids[0])])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmForge.upgradeAwake", vec![Value::Int(awake_ids[1])], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.rebornAwake",
                vec![Value::dense_array(vec![Value::Int(awake_ids[1])])],
                false,
            )
            .err,
        "ok"
    );

    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryGodArm",
                vec![Value::dense_array(vec![Value::Int(godarm_ids[0])])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmForge.godArmUpgrade",
                vec![Value::Int(godarm_ids[1]), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.rebornGodArm",
                vec![Value::dense_array(vec![Value::Int(godarm_ids[1])])],
                false,
            )
            .err,
        "ok"
    );

    // Reborn upgraded Hero (`main_406`), Arm (`iid_weap`), Treasure (`iid_treas`), Spirit (`iid_sp1`)
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.rebornHero",
                vec![Value::dense_array(vec![Value::Int(main_406)])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.rebornArm",
                vec![Value::dense_array(vec![Value::Int(iid_weap as i32)])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.rebornTreasure",
                vec![Value::dense_array(vec![Value::Int(iid_treas as i32)])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.rebornSpirit",
                vec![Value::dense_array(vec![Value::Int(iid_sp1 as i32)])],
                false,
            )
            .err,
        "ok"
    );

    // Remove `hid_426` from Buddy slot 1 (`hid = 0`) first so it returns to bench before decomposing!
    let clear_buddy = client.call_rpc(
        "tmFormation.setBuddy",
        vec![Value::Int(1), Value::Int(0)],
        false,
    );
    assert_eq!(clear_buddy.err, "ok");
    assert_eq!(clear_buddy.ret, Value::Bool(true));

    // Decompose bench Hero (`tmRefinery.refineryHeros` exact `NetConst.lua:179` spelling!),
    // Arm, Treasure, Pet, Spirit (`resolveSpirit`), TopAnimal (`tmRefinery.refineryTopAnimal`), SoulSkill (`soulSkill.refinery`)
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryHeros",
                vec![Value::dense_array(vec![Value::Int(hid_426 as i32)])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryArm",
                vec![Value::dense_array(vec![Value::Int(arm_113002[0])])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryTreasure",
                vec![Value::dense_array(vec![Value::Int(tr_182002[0])])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryPet",
                vec![Value::dense_array(vec![Value::Int(pet_ids[0])])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "refinery.resolveSpirit",
                vec![Value::dense_array(vec![Value::Int(sp_200102[0])])],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmRefinery.refineryTopAnimal",
                vec![Value::dense_array(vec![Value::Int(iid_ta as i32)])],
                false,
            )
            .err,
        "ok"
    );
    let ss_dec = client.call_rpc(
        "soulSkill.refinery",
        vec![Value::dense_array(vec![Value::Int(ss_1400101[0])])],
        false,
    );
    assert_eq!(ss_dec.err, "ok");

    drop(client);
    server.shutdown();
}

#[test]
fn wave2_all_playable_modes_pipelined_resilience_and_b08_b19_restart_e2e() {
    let tmp = TempDirGuard::new("w2_modes_restart");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict server");

    let (mut client, uid, _) = wave2_login_and_enter(
        server.http_addr,
        server.tcp_addr,
        "w2_modes_gamma",
        1,
        "LữBốW2Play",
        None,
    );

    for cmd in [
        "/level 95",
        "/vip 12",
        "/gold 500000",
        "/silver 20000000",
        "/item 22102 30",
        "/mail 17002 5",
    ] {
        client.gm(cmd);
    }
    // Top up execution via stamina pills for full campaign + dungeon runs
    let bag_init = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let (gid_pill, _) = find_bag_entry_by_tid(&bag_init, "item", 22_102).unwrap();
    assert_eq!(
        client
            .call_rpc(
                "exchange.useItemInBag",
                vec![Value::Int(gid_pill), Value::Int(15)],
                false,
            )
            .err,
        "ok"
    );
    let _ = client.drain_pushes();

    // =========================================================================
    // 1. Campaign (`copy.*`), Chapter Unlock `1001 -> 1002`, `sweep` Top-Level Array,
    //    `timeMachineCopy.*`, `ecopy.*` & `copy_daily.*`
    // =========================================================================
    for stage in [100_101, 100_102, 100_103, 100_105, 100_106] {
        assert_eq!(
            client
                .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(stage)], false)
                .err,
            "ok"
        );
        assert_eq!(
            client
                .call_rpc(
                    "copy.pass",
                    vec![Value::Int(1001), Value::Int(stage), Value::empty_array()],
                    false,
                )
                .err,
            "ok"
        );
    }
    // Chapter `1002` AND Elite Chapter `2001` (`level >= 26`) must now be unlocked!
    let clist = client.call_rpc("copy.getList", vec![Value::Int(1)], false).ret;
    assert!(
        clist
            .get_field("copyData")
            .and_then(|cd| cd.get_field("1002"))
            .is_some(),
        "clearing 100106 must unlock chapter 1002"
    );
    // `copy.sweep` (`CopySweepPanel.lua:79` requires top-level 1-indexed `Value::Array`!)
    let sweep = client.call_rpc(
        "copy.sweep",
        vec![Value::Int(1001), Value::Int(100_101), Value::Int(2)],
        false,
    );
    assert_eq!(sweep.err, "ok");
    let Value::Array { dense: sweep_rounds, .. } = &sweep.ret else {
        panic!("copy.sweep must return top-level Array, got {:?}", sweep.ret);
    };
    assert_eq!(sweep_rounds.len(), 2);
    assert_eq!(
        client
            .call_rpc(
                "copy.fetchBoxReward",
                vec![Value::Int(1001), Value::Int(100_101)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("copy.fetchPrize", vec![Value::Int(1001), Value::Int(2)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.resetAtk",
                vec![Value::Int(1001), Value::Int(100_101)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("copy.fetchFresherReward", vec![], false).err,
        "ok"
    );

    // `timeMachineCopy.*` (`100_104` is exclusive to TM 10-stage chapter `1001`!)
    assert_eq!(client.call_rpc("timeMachineCopy.getList", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("timeMachineCopy.getCopy", vec![Value::Int(1001)], false)
            .err,
        "ok"
    );
    for tm_stage in [100_101, 100_102, 100_103, 100_104] {
        assert_eq!(
            client
                .call_rpc(
                    "timeMachineCopy.attack",
                    vec![Value::Int(1001), Value::Int(tm_stage)],
                    false,
                )
                .err,
            "ok"
        );
        assert_eq!(
            client
                .call_rpc(
                    "timeMachineCopy.pass",
                    vec![Value::Int(1001), Value::Int(tm_stage)],
                    false,
                )
                .err,
            "ok"
        );
    }

    // Elite Copy (`ecopy.*`)
    assert_eq!(client.call_rpc("ecopy.getEliteCopyInfo", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("ecopy.getCopy", vec![Value::Int(2001)], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("ecopy.attack", vec![Value::Int(2001), Value::Int(200_101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("ecopy.pass", vec![Value::Int(2001), Value::Int(200_101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "ecopy.sweep",
                vec![Value::Int(2001), Value::Int(200_101), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("ecopy.reset", vec![Value::Int(2001), Value::Int(200_101)], false)
            .err,
        "ok"
    );

    // Daily Copy (`copy_daily.*` & `timeMachineCopy_daily.*`)
    let dc_info = client.call_rpc("copy_daily.getInfo", vec![Value::Int(1)], false);
    assert_eq!(dc_info.err, "ok");
    assert!(matches!(dc_info.ret.get_field("pass"), Some(Value::Array { .. })));
    assert_eq!(
        client
            .call_rpc("copy_daily.attack", vec![Value::Int(1), Value::Int(101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("copy_daily.pass", vec![Value::Int(1), Value::Int(101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("copy_daily.sweep", vec![Value::Int(1), Value::Int(101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("copy_daily.buyAtkNum", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("timeMachineCopy_daily.getInfo", vec![], false)
            .err,
        "ok"
    );

    // =========================================================================
    // 2. All 12 `babeltower.*` RPCs + `dota.*` / `purgatory.*` + `awakeCopy.*`
    //    + `rebel.getRebelInfo` / `boss.*` + `discover.*` + `devilCopy.*` + `soaringCopy.*`
    // =========================================================================
    assert_eq!(client.call_rpc("babeltower.getBabeltowerInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("babeltower.getBagInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("babeltower.setIdx", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("babeltower.attack", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "babeltower.answer",
                vec![Value::Int(1), Value::Int(2), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "babeltower.specialEvent",
                vec![Value::Int(1), Value::Int(4)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("babeltower.passFloor", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "babeltower.receiveReward",
                vec![Value::Int(1), Value::Int(1)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("babeltower.autoReceiveReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("babeltower.buyAtkNum", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("babeltower.reset", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("babeltower.sweep", vec![], false).err, "ok");

    // Dota Tower & Purgatory
    assert_eq!(client.call_rpc("dota.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("dota.attack", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("dota.pass", vec![Value::Int(1), Value::Bool(true)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("dota.openBox", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("dota.buyAtkNum", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("dota.reset", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("dota.sweep", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("purgatory.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("purgatory.attack", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("purgatory.pass", vec![Value::Int(1)], false).err, "ok");

    // AwakeCopy
    assert_eq!(client.call_rpc("awakeCopy.getAwakeCopyInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("awakeCopy.getRoomList", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("awakeCopy.quickBattle", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("awakeCopy.buyNum", vec![Value::Int(1)], false).err,
        "ok"
    );

    // Rebel (`rebel.getRebelInfo`) & World Boss
    let reb_info = client.call_rpc("rebel.getRebelInfo", vec![], false);
    assert_eq!(reb_info.err, "ok");
    assert!(reb_info.ret.get_field("rebel_list").is_some() || reb_info.ret.get_field("list").is_some() || matches!(reb_info.ret, Value::Object(_)));
    assert_eq!(client.call_rpc("rebel.enterRebel", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("rebel.attackRebel", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("rebel.buyRebelAtkNum", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("boss.getBossData", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("boss.attack", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("boss.getFiendInfo", vec![], false).err, "ok");

    // Discover, DevilCopy, SoaringCopy
    assert_eq!(client.call_rpc("discover.getRewardCity", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("discover.getDiscover", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("discover.attack", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("discover.pass", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("discover.patrol", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("discover.receivePatrolReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );

    for ns in ["devilCopy", "soaringCopy"] {
        assert_eq!(client.call_rpc(&format!("{ns}.getLoginInfo"), vec![], false).err, "ok");
        assert_eq!(client.call_rpc(&format!("{ns}.getInfo"), vec![], false).err, "ok");
        assert_eq!(
            client
                .call_rpc(&format!("{ns}.getCopy"), vec![Value::Int(1)], false)
                .err,
            "ok"
        );
        assert_eq!(
            client
                .call_rpc(&format!("{ns}.attack"), vec![Value::Int(1)], false)
                .err,
            "ok"
        );
        assert_eq!(
            client
                .call_rpc(&format!("{ns}.pass"), vec![Value::Int(1)], false)
                .err,
            "ok"
        );
        assert_eq!(
            client
                .call_rpc(&format!("{ns}.buyAttackTimes"), vec![Value::Int(1)], false)
                .err,
            "ok"
        );
    }

    // =========================================================================
    // 3. Arena, TimeMachineArena, Mail/TM Mail, Sign/SuperCheckin/Online/DailyTask/Achievements/EatChicken/ImperialCity
    // =========================================================================
    assert_eq!(client.call_rpc("arena.enterArena", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("arena.getRankList", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("arena.challenge", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("arena.buyChallengeTimes", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("arena.fetchChallengeNumReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("timeMachineArena.getArenaInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("timeMachineArena.challenge", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("tmArena.enterArena", vec![], false).err, "ok");

    // Mail & TM Mail / TM Reward
    let mlist = client.call_rpc(
        "mail.getMailBoxList",
        vec![Value::Int(0), Value::Int(50), Value::String("true".into())],
        false,
    );
    assert_eq!(mlist.err, "ok");
    assert_eq!(client.call_rpc("mail.drawAllMailItems", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc(
                "tmMail.getMailBoxList",
                vec![Value::Int(0), Value::Int(50), Value::String("true".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmReward.getRewardList", vec![Value::Int(0), Value::Int(50)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "tmReward.giftByCode",
                vec![Value::String("GSERVERVIP888".into())],
                false,
            )
            .err,
        "ok"
    );

    // Daily Progression & City / ImperialCity
    assert_eq!(client.call_rpc("sign.getNormalInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("sign.gainNormalSignReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("superCheckin.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("superCheckin.sign", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("superCheckin.fetchReward", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("openOnline.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("achievements.getShowAchievementsPointReward", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("online.getOnlineInfo", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("online.recv", vec![Value::Int(1)], false).err,
        "ok"
    );
    assert_eq!(client.call_rpc("dailytask.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("dailytask.receiveTask", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dailytask.receiveActivePoint", vec![Value::Int(20)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("dailytask.receiveAllTask", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("achievements.getShowAchievements", vec![], false).err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("achievements.fetchPrize", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(client.call_rpc("eatChicken.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("eatChicken.eat", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("city.enterShadowInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("imperialcity.getEnterInfo", vec![], false).err, "ok");
    assert_eq!(
        client.call_rpc("imperialcity.enter", vec![Value::Int(1)], false).err,
        "ok"
    );

    let init_raffle_sub = client
        .call_rpc("raffle.getInfo", vec![], false)
        .ret
        .get_field("raffle")
        .cloned()
        .expect("raffle sub-table");
    assert_eq!(
        client.call_rpc("raffle.multiRaffle", vec![Value::Int(2)], false).err,
        "ok"
    );
    let pre_raffle_sub = client
        .call_rpc("raffle.getInfo", vec![], false)
        .ret
        .get_field("raffle")
        .cloned()
        .expect("raffle sub-table after 10-pull");
    assert_ne!(
        pre_raffle_sub, init_raffle_sub,
        "expected tavern raffle sub-table to advance after multiRaffle"
    );

    // =========================================================================
    // 4. Pipelined Malformed AMF3 RPC Resilience (`tcp_server.rs`)
    // =========================================================================
    let _ = client.drain_pushes();
    let bad_lcpacket = gserver_protocol::frame::encode_c2s_lcpacket(&[0xFF, 0x00, 0x7F], false).unwrap();
    client.seq += 1;
    let pipe_cb = format!("user.getUser_{}", client.seq);
    let good_req = RpcRequest::new("user.getUser", vec![], &client.token, pipe_cb.clone());
    let good_lcpacket = good_req.to_lcpacket_frame(false).unwrap();
    let mut pipelined = Vec::with_capacity(bad_lcpacket.len() + good_lcpacket.len());
    pipelined.extend_from_slice(&bad_lcpacket);
    pipelined.extend_from_slice(&good_lcpacket);
    client
        .stream
        .write_all(&pipelined)
        .expect("write pipelined bad + good frames");
    client.stream.flush().unwrap();

    // Read pipelined `user.getUser` response — connection MUST NOT stall!
    let mut pre_restart_user: Option<Value> = None;
    let mut buf = [0u8; 4096];
    while pre_restart_user.is_none() {
        while let Some(frame) = client.rx.next_frame().unwrap() {
            let batch = decode_s2c_frame_batch(&frame).unwrap();
            for env in batch.items {
                if env.callback_name.as_deref() == Some(pipe_cb.as_str()) {
                    assert_eq!(env.err, "ok");
                    pre_restart_user = Some(env.ret);
                }
            }
        }
        if pre_restart_user.is_none() {
            let n = client.stream.read(&mut buf).expect("pipelined frame must not stall");
            assert!(n > 0);
            client.rx.feed(&buf[..n]);
        }
    }
    let pre_u = pre_restart_user.unwrap();
    let pre_tower = pre_u.get_field("tower_num").and_then(Value::as_i64).unwrap_or(0);
    let pre_soul = pre_u.get_field("hero_soul").and_then(Value::as_i64).unwrap_or(0);
    let pre_bag = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let (pre_weap_gid, pre_weap_iid) =
        find_bag_entry_by_tid(&pre_bag, "arm", 112_001).expect("starter weapon in arm bag");
    assert!(
        (10_001..=740_000).contains(&pre_weap_gid),
        "B-08: weapon GID {pre_weap_gid} must lie inside BagData:getBagTypeByGid range"
    );

    // =========================================================================
    // 5. Cold WAL Restart (`B-08` Authentic GIDs + `B-19` `TavernRaffleEngine` State + Currencies)
    // =========================================================================
    drop(client);
    server.shutdown();

    let server2 = RunningServer::start(cfg).expect("cold restart server");
    let (mut cold_client, _, _) = wave2_login_and_enter(
        server2.http_addr,
        server2.tcp_addr,
        "w2_modes_gamma",
        1,
        "LữBốW2Play",
        Some(uid),
    );

    let post_raffle_sub = cold_client
        .call_rpc("raffle.getInfo", vec![], false)
        .ret
        .get_field("raffle")
        .cloned()
        .expect("raffle sub-table after cold restart");
    assert_eq!(
        post_raffle_sub, pre_raffle_sub,
        "B-19: TavernRaffleEngine raffle state must survive cold WAL restart"
    );

    let post_bag = cold_client.call_rpc("bag.bagInfo", vec![], false).ret;
    let (post_weap_gid, post_weap_iid) =
        find_bag_entry_by_tid(&post_bag, "arm", 112_001).expect("weapon after cold restart");
    assert_eq!(
        (post_weap_gid, post_weap_iid),
        (pre_weap_gid, pre_weap_iid),
        "B-08: authentic sub-bag GID & item_id must be 100% preserved across cold restart"
    );

    let post_u = cold_client.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(post_u.get_field("tower_num").and_then(Value::as_i64), Some(pre_tower));
    assert_eq!(post_u.get_field("hero_soul").and_then(Value::as_i64), Some(pre_soul));

    drop(cold_client);
    server2.shutdown();
}


fn val_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

#[test]
fn active_events_instant_buy_welfare_passes_vip_and_wal_restart_e2e() {
    // 0. Verify `platform_override/platform/config.json` uses `"pl": "vngandroid"`
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let plat_cfg_path = manifest_dir
        .parent()
        .unwrap()
        .join("gserver-qa-harness/client_launcher/platform_override/platform/config.json");
    let plat_cfg_str = fs::read_to_string(&plat_cfg_path).expect("read platform_override config.json");
    let plat_cfg_json = parse_json(&plat_cfg_str).expect("parse platform_override config.json");
    assert_eq!(
        plat_cfg_json.get("pl").and_then(JsonValue::as_str),
        Some("vngandroid"),
        "platform_override config.json must advertise vngandroid"
    );

    // Start strict GServer with initial_vip = 2, initial_level = 65 so we can verify VIP progression -> 16!
    let tmp = TempDirGuard::new("active_events_instant_buy");
    let mut cfg = DaemonConfig::strict_all(tmp.path.clone());
    cfg.starter.initial_vip = 2;
    cfg.starter.initial_level = 65;
    cfg.starter.gold = 80_000;
    let server = RunningServer::start(cfg.clone()).expect("start strict server");

    let (mut client, uid, _) = wave2_login_and_enter(
        server.http_addr,
        server.tcp_addr,
        "events_instant_buy_dev1",
        1,
        "GiaCátLượngEv",
        None,
    );
    assert!(uid > 0);
    let _ = client.drain_pushes();

    // =========================================================================
    // 1. Active Official Event Schedule (`[tm]activity.getActivityConf` & `allActivity.getActivityInfo`)
    // =========================================================================
    for m in ["activity.getActivityConf", "tmActivity.getActivityConf"] {
        let conf_env = client.call_rpc(m, vec![Value::Int(0)], false);
        assert_eq!(conf_env.err, "ok", "{m} failed: {conf_env:?}");
        assert!(
            conf_env.ret.get_field("version").and_then(Value::as_i64).unwrap_or(0) >= 1,
            "{m} version must be >= 1"
        );
        let arr_data = conf_env.ret.get_field("arrData").expect("arrData present");
        assert!(
            arr_data.get_field("activity_time_machine").is_some(),
            "{m} must activate activity_time_machine"
        );
        assert!(
            arr_data.get_field("activity_recharge_double").is_none(),
            "{m} must NEVER include nil-proxy activity_recharge_double"
        );
        for &req_key in gserver_gameplay::festival_conf::ACTIVE_FESTIVAL_KEYS {
            assert!(
                arr_data.get_field(req_key).is_some(),
                "{m} missing expected active festival `{req_key}`"
            );
        }
        if let Value::Object(entries) = arr_data {
            for (act_name, entry) in entries.iter() {
                let start_t = entry.get_field("start_time").and_then(Value::as_i64).unwrap_or(0);
                let end_t = entry.get_field("end_time").and_then(Value::as_i64).unwrap_or(0);
                assert!(end_t > start_t && start_t > 0, "{act_name} must have active start/end window");
                let csv_data = entry.get_field("data").and_then(Value::as_str).unwrap_or("");
                if !csv_data.is_empty() {
                    gserver_gameplay::festival_conf::validate_base_csv_reader(csv_data)
                        .unwrap_or_else(|e| panic!("CSV validation failed for {act_name}: {e}"));
                }
            }
        } else if let Value::Array { assoc, .. } = arr_data {
            assert!(!assoc.is_empty(), "{m} arrData assoc must be non-empty");
            for (act_name, entry) in assoc {
                let start_t = entry.get_field("start_time").and_then(Value::as_i64).unwrap_or(0);
                let end_t = entry.get_field("end_time").and_then(Value::as_i64).unwrap_or(0);
                assert!(end_t > start_t && start_t > 0, "{act_name} must have active start/end window");
                let csv_data = entry.get_field("data").and_then(Value::as_str).unwrap_or("");
                if !csv_data.is_empty() {
                    gserver_gameplay::festival_conf::validate_base_csv_reader(csv_data)
                        .unwrap_or_else(|e| panic!("CSV validation failed for {act_name}: {e}"));
                }
            }
        }
    }

    let all_act = client.call_rpc("allActivity.getActivityInfo", vec![], false);
    assert_eq!(all_act.err, "ok");
    assert!(
        all_act.ret.get_field("activity_login_reward").is_some()
            && all_act.ret.get_field("activity_recharge").is_some()
            && all_act.ret.get_field("activity_consume").is_some(),
        "allActivity.getActivityInfo must expose active festival player state"
    );
    assert_eq!(client.call_rpc("tmAllActivity.getActivityInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("switchfunc.getSwitch", vec![], false).err, "ok");

    // =========================================================================
    // 2. `Ưu Đãi Mỗi Ngày/Tuần/Tháng/Shop/Quà` (`[tm]dailyDiscount.*` + `buy_type = 4`)
    // =========================================================================
    let dd0 = client.call_rpc("dailyDiscount.getInfo", vec![], false);
    assert_eq!(dd0.err, "ok");
    assert_eq!(
        dd0.ret
            .get_field("canRecDayPreBuy")
            .and_then(|m| m.get_field("1"))
            .and_then(Value::as_i64),
        Some(1),
        "0 VND free pack (id=1) must be immediately claimable on fresh character"
    );
    assert_eq!(dd0.ret.get_field("canDayPreBuy").and_then(val_bool), Some(true));
    assert_eq!(dd0.ret.get_field("dayPreBuyTomorrow").and_then(val_bool), Some(false));

    let g_before_free = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    let (dd_free_envs, dd_free_midx, dd_free_main) = client.call_rpc_with_raw_ordered(
        "dailyDiscount.receive",
        vec![Value::Int(1)],
        None,
        Some("user.updateUser"),
    );
    assert_eq!(dd_free_main.err, "ok");
    assert_eq!(dd_free_main.ret.as_str(), Some("ok"));
    let bag_idx_free = dd_free_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("bag.update"))
        .expect("bag.update before dailyDiscount.receive");
    let usr_idx_free = dd_free_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("user.updateUser"))
        .expect("user.updateUser after dailyDiscount.receive");
    assert!(bag_idx_free < dd_free_midx && dd_free_midx < usr_idx_free);
    let g_after_free = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(g_after_free - g_before_free, 20, "0 VND free pack must grant +20 NB");

    // 1-Click `pay.instantBuy` on `5000 VND` (`buy_type = 4, item_id = 2`)!
    let (ib2_envs, ib2_midx, ib2_main) = client.call_rpc_with_raw_ordered(
        "pay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(102)),
            ("pay_price", Value::Int(5_000)),
            ("pay_type", Value::String("04".into())),
            ("product_name", Value::String("Gói Ưu Đãi 5K".into())),
            (
                "extra_data",
                Value::Array {
                    dense: vec![Value::Int(4), Value::Int(2), Value::Int(102)],
                    assoc: vec![],
                },
            ),
        ])],
        None,
        Some("dailyDiscount.normalUpdate"),
    );
    assert_eq!(ib2_main.err, "ok");
    let ib2_bag_idx = ib2_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("bag.update"))
        .expect("bag.update on 5000 VND ActDaily");
    let ib2_usr_idx = ib2_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("user.updateUser"))
        .expect("user.updateUser on 5000 VND ActDaily");
    let ib2_norm_idx = ib2_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("dailyDiscount.normalUpdate"))
        .expect("dailyDiscount.normalUpdate on 5000 VND ActDaily");
    assert!(
        ib2_bag_idx < ib2_midx && ib2_midx < ib2_usr_idx && ib2_midx < ib2_norm_idx,
        "S2C payment pushes must follow strict pre/post main_env ordering"
    );
    assert_eq!(
        ib2_envs[ib2_norm_idx].ret.get_field("voucher").and_then(val_bool),
        Some(false),
        "voucher must NEVER be true on dailyDiscount.normalUpdate"
    );

    // 1-Click `pay.instantBuy` on `249000 VND` 8-day pre-buy (`buy_type = 4, item_id = 5`)!
    let (ib5_envs, ib5_midx, ib5_main) = client.call_rpc_with_raw_ordered(
        "pay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(105)),
            ("pay_price", Value::Int(249_000)),
            ("pay_type", Value::String("04".into())),
            ("buy_type", Value::Int(4)),
            ("item_id", Value::Int(5)),
        ])],
        None,
        Some("dailyDiscount.preBuyUpdate"),
    );
    assert_eq!(ib5_main.err, "ok");
    let ib5_pre_idx = ib5_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("dailyDiscount.preBuyUpdate"))
        .expect("dailyDiscount.preBuyUpdate after 8-day prebuy");
    assert!(ib5_pre_idx > ib5_midx);
    assert_eq!(
        ib5_envs[ib5_pre_idx].ret.get_field("voucher").and_then(val_bool),
        Some(false)
    );

    // `receiveAllReward` (`Nhận nhanh`) claims unlocked daily packs 3 & 4!
    let rec_all = client.call_rpc("dailyDiscount.receiveAllReward", vec![], false);
    assert_eq!(rec_all.err, "ok");
    assert_eq!(rec_all.ret.as_str(), Some("ok"));

    let dd_after_pre = client.call_rpc("dailyDiscount.getInfo", vec![], false).ret;
    assert_eq!(dd_after_pre.get_field("canDayPreBuy").and_then(val_bool), Some(false));
    assert!(dd_after_pre.get_field("dayRecNum").and_then(Value::as_i64).unwrap_or(0) >= 1);
    assert_eq!(
        dd_after_pre
            .get_field("rechargePointRec")
            .and_then(|m| m.get_field("1"))
            .and_then(Value::as_i64),
        Some(2),
        "300-point milestone must be state=2 (claimable) after 600+ NB recharge"
    );

    // `Shop Ưu Đãi` (`dailyDiscount.redeem`) using `Vé Ưu Đãi` (`14374`)
    let red = client.call_rpc(
        "dailyDiscount.redeem",
        vec![Value::Int(15), Value::Int(1)],
        false,
    );
    assert_eq!(red.err, "ok", "dailyDiscount.redeem failed: {red:?}");

    // `Quà Ưu Đãi` milestone claim (`dailyDiscount.recRechargeReward(1)`)
    let rec_pt = client.call_rpc("dailyDiscount.recRechargeReward", vec![Value::Int(1)], false);
    assert_eq!(rec_pt.err, "ok");

    // `dailyDiscount.useVoucher(6)` -> `voucher == false`
    let (uv6_envs, uv6_midx, uv6_main) = client.call_rpc_with_raw_ordered(
        "dailyDiscount.useVoucher",
        vec![Value::Int(6)],
        None,
        Some("dailyDiscount.normalUpdate"),
    );
    assert_eq!(uv6_main.err, "ok");
    let uv6_pidx = uv6_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("dailyDiscount.normalUpdate"))
        .unwrap();
    assert!(uv6_pidx > uv6_midx);
    assert_eq!(
        uv6_envs[uv6_pidx].ret.get_field("voucher").and_then(val_bool),
        Some(false)
    );

    // =========================================================================
    // 3. `Quà Ngày` (`activityDailyRecharge2`), `Quà Siêu Ưu Đãi` (`activityWeekGift`),
    //    `Tam Quốc Chí Tôn Lệnh` (`activityQuarter`)
    // =========================================================================
    assert_eq!(client.call_rpc("activityDailyRecharge2.getInfo", vec![], false).err, "ok");
    let (dr2_envs, dr2_midx, dr2_main) = client.call_rpc_with_raw_ordered(
        "pay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(201)),
            ("pay_price", Value::Int(25_000)),
            ("pay_type", Value::String("04".into())),
            ("buy_type", Value::Int(12)),
            ("item_id", Value::Int(1)),
        ])],
        None,
        Some("activityDailyRecharge2.update"),
    );
    assert_eq!(dr2_main.err, "ok");
    let dr2_pidx = dr2_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("activityDailyRecharge2.update"))
        .unwrap();
    assert!(dr2_pidx > dr2_midx);
    assert_eq!(
        dr2_envs[dr2_pidx].ret.get_field("voucher").and_then(val_bool),
        Some(false)
    );
    assert_eq!(
        client
            .call_rpc("tmActivityDailyRecharge2.useVoucher", vec![Value::Int(2)], false)
            .err,
        "ok"
    );

    // `activityWeekGift`: `getInfo` + `buyGift(1)` (type=1 gold gift) + recharge unlock `type=2`
    let wg0 = client.call_rpc("activityWeekGift.getInfo", vec![], false);
    assert_eq!(wg0.err, "ok");
    assert_eq!(wg0.ret.get_field("day_level").and_then(Value::as_i64), Some(65));
    assert_eq!(
        client.call_rpc("activityWeekGift.buyGift", vec![Value::Int(1)], false).err,
        "ok"
    );
    // Recharge exact 300 NB (`30 RMB`) and claim any unlocked `type=2` gift from `wg_after["2"]`!
    assert_eq!(
        client
            .call_rpc(
                "pay.instantBuy",
                vec![Value::map([
                    ("pay_id", Value::Int(1003)),
                    ("pay_price", Value::Int(99_000)),
                    ("pay_type", Value::String("00".into())),
                    ("pay_row", Value::map([("vip_exp", Value::Int(300)), ("base_reward", Value::Int(300))])),
                ])],
                false,
            )
            .err,
        "ok"
    );
    let wg1 = client.call_rpc("activityWeekGift.getInfo", vec![], false).ret;
    if let Some(Value::Object(t2_map)) = wg1.get_field("2") {
        if let Some((unlocked_k, _)) = t2_map.iter().next() {
            if let Ok(gid) = unlocked_k.parse::<i32>() {
                assert_eq!(
                    client
                        .call_rpc("activityWeekGift.receiveReward", vec![Value::Int(gid)], false)
                        .err,
                    "ok"
                );
            }
        }
    }

    // `Tam Quốc Chí Tôn Lệnh` (`activityQuarter`, `buy_type = 8`)
    let aq0 = client.call_rpc("activityQuarter.getInfo", vec![], false);
    assert_eq!(aq0.err, "ok");
    assert_eq!(aq0.ret.get_field("buyTime").and_then(Value::as_i64), Some(0));
    let (aq_envs, aq_midx, aq_main) = client.call_rpc_with_raw_ordered(
        "pay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(301)),
            ("pay_price", Value::Int(349_000)),
            ("pay_type", Value::String("04".into())),
            ("buy_type", Value::Int(8)),
            ("item_id", Value::Int(1)),
        ])],
        None,
        Some("activityQuarter.update"),
    );
    assert_eq!(aq_main.err, "ok");
    let aq_pidx = aq_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("activityQuarter.update"))
        .unwrap();
    assert!(aq_pidx > aq_midx);
    let aq_rec = client.call_rpc("activityQuarter.recReward", vec![Value::Int(1)], false);
    assert_eq!(aq_rec.err, "ok");
    assert!(
        aq_rec
            .ret
            .get_field("rewardRec")
            .and_then(|r| r.get_field("1"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
    );

    // =========================================================================
    // 4. Gold Pack (`"00"`), Voucher Coin (`"05"`), `Nạp lần đầu` (`firstGift`),
    //    `Báo Danh VIP` (`sign.*` & `superSign.*`), and `Thẻ Tháng / Thẻ Chí Tôn` (`monthCard.*`)
    // =========================================================================
    let mc_empty = client.call_rpc("monthCard.getInfo", vec![], false);
    assert_eq!(mc_empty.err, "ok");
    if let Value::Object(m) = &mc_empty.ret {
        assert!(
            m.dynamic_members.is_empty() && m.sealed_members.is_empty(),
            "unbought monthCard.getInfo must be empty"
        );
    }

    // Gold Pack (`"00"`, `999_000 VND` -> `2500 NB` + first-recharge bonus + `show_gain_popup = true`)
    let gp_buy = client.call_rpc(
        "pay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(9)),
            ("pay_price", Value::Int(999_000)),
            ("pay_type", Value::String("00".into())),
        ])],
        false,
    );
    assert_eq!(gp_buy.err, "ok");
    assert_eq!(gp_buy.ret.get_field("show_gain_popup").and_then(val_bool), Some(true));

    // Voucher Coin (`"05"`, `recharge_dianquan.db` `id = 1` -> `voucher_coin` + `voucher.recharge` push)
    let (vc_envs, vc_midx, vc_main) = client.call_rpc_with_raw_ordered(
        "pay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(501)),
            ("pay_price", Value::Int(25_000)),
            ("pay_type", Value::String("05".into())),
            (
                "extra_data",
                Value::Array {
                    dense: vec![Value::Int(1), Value::Int(501)],
                    assoc: vec![],
                },
            ),
        ])],
        None,
        Some("voucher.recharge"),
    );
    assert_eq!(vc_main.err, "ok");
    let vc_pidx = vc_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("voucher.recharge"))
        .unwrap();
    assert!(vc_pidx > vc_midx);

    // `firstGift`: total recharged NB is now > 2880 -> claim all 3 tiers (`60 / 980 / 2880`)!
    let fg_nb = client.call_rpc("firstGift.getRechargeGold", vec![], false);
    assert_eq!(fg_nb.err, "ok");
    assert!(fg_nb.ret.as_i64().unwrap_or(0) >= 2_880);
    for tier in [1, 2, 3] {
        let fg = client.call_rpc("firstGift.receiveReward", vec![Value::Int(tier)], false);
        assert_eq!(fg.err, "ok", "firstGift tier {tier} failed: {fg:?}");
    }
    assert_ne!(
        client.call_rpc("firstGift.receiveReward", vec![Value::Int(1)], false).err,
        "ok",
        "duplicate firstGift claim must be rejected"
    );

    // `Báo Danh` & `Báo Danh VIP` (`sign.*` & `tmSuperSign.*`)
    let s_info = client.call_rpc("sign.getSignInfo", vec![], false);
    assert_eq!(s_info.err, "ok");
    assert_eq!(
        s_info
            .ret
            .get_field("va_recharge_sign")
            .and_then(|v| v.get_field("8"))
            .and_then(val_bool),
        Some(false),
        "va_recharge_sign['8'] must be false (unlocked, unclaimed) after recharge"
    );
    assert_eq!(
        client.call_rpc("sign.gainRechargeSignReward", vec![Value::Int(8)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("sign.gainRechargeSignReward", vec![Value::Int(40)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmSign.gainRechargeSignReward", vec![Value::Int(100)], false).err,
        "ok"
    );
    let s_info2 = client.call_rpc("sign.getSignInfo", vec![], false).ret;
    assert_eq!(
        s_info2
            .get_field("va_recharge_sign")
            .and_then(|v| v.get_field("8"))
            .and_then(val_bool),
        Some(true),
        "va_recharge_sign['8'] must become true once claimed"
    );
    assert_eq!(client.call_rpc("sign.signToday", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("sign.gainVipSignReward", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("sign.gainAccSignReward", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("tmSuperSign.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("tmSuperSign.sign", vec![Value::Int(1)], false).err, "ok");

    // `MonthCard` (`"01"`) + `SupremeCard` (`"02"` via `tmPay.instantBuy`) + daily claims!
    let (mc1_envs, mc1_midx, mc1_main) = client.call_rpc_with_raw_ordered(
        "pay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(1)),
            ("pay_price", Value::Int(99_000)),
            ("pay_type", Value::String("01".into())),
        ])],
        None,
        Some("re.monthCard.updateCardInfo"),
    );
    assert_eq!(mc1_main.err, "ok");
    assert!(
        mc1_envs
            .iter()
            .position(|e| e.callback_name.as_deref() == Some("re.monthCard.updateCardInfo"))
            .unwrap()
            > mc1_midx
    );
    let (mc2_envs, mc2_midx, mc2_main) = client.call_rpc_with_raw_ordered(
        "tmPay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(2)),
            ("pay_price", Value::Int(249_000)),
            ("pay_type", Value::String("02".into())),
        ])],
        None,
        Some("tmRe.monthCard.updateCardInfo"),
    );
    assert_eq!(mc2_main.err, "ok");
    assert!(
        mc2_envs
            .iter()
            .position(|e| e.callback_name.as_deref() == Some("tmRe.monthCard.updateCardInfo"))
            .unwrap()
            > mc2_midx
    );
    assert_eq!(client.call_rpc("monthCard.receiveReward", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("tmMonthCard.receiveReward", vec![Value::Int(2)], false).err, "ok");

    // =========================================================================
    // 5. Card Passes (`Weekly/Monthly/Beauty`), Funds, `Hoạt động`, `activeTaskShop`,
    //    `activity8Years`, `activityBattlePass`, `crossGuildWar` (`buy_type = 10 & 27`)
    // =========================================================================
    for (m_info, bt, push_cb) in [
        ("activityWeekly.getInfo", 1, "activityWeekly.update"),
        ("activityMonthly.getInfo", 2, "activityMonthly.update"),
        ("activityBeauty.getInfo", 15, "activityBeauty.update"),
    ] {
        assert_eq!(client.call_rpc(m_info, vec![], false).err, "ok");
        let (p_envs, p_midx, p_main) = client.call_rpc_with_raw_ordered(
            "pay.instantBuy",
            vec![Value::map([
                ("pay_id", Value::Int(600 + bt)),
                ("pay_price", Value::Int(99_000)),
                ("pay_type", Value::String("04".into())),
                ("buy_type", Value::Int(bt)),
                ("item_id", Value::Int(1)),
            ])],
            None,
            Some(push_cb),
        );
        assert_eq!(p_main.err, "ok");
        assert!(
            p_envs
                .iter()
                .position(|e| e.callback_name.as_deref() == Some(push_cb))
                .unwrap()
                > p_midx
        );
    }
    assert_eq!(client.call_rpc("activityWeekly.oneKeyRec", vec![], false).err, "ok");

    // VIP Benefits, Growth, Funds & `Hoạt động`
    assert_eq!(client.call_rpc("vipBenefit.getBenefitInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("vipBenefit.makeDailyBenefit", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("weekGift.buy", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("growUp.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("growth.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("growth.getNum", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("growth.buy", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("growth.receiveReward", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("firstWeek.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("activityMonthFund.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("activityWeekFund.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("activityRechargeFund.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("multipleFunds.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("multipleFunds.useVoucher", vec![Value::Int(1)], false).err, "ok");

    assert_eq!(client.call_rpc("discount.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("discount.buy", vec![Value::Int(1), Value::Int(3)], false).err, "ok");
    assert_eq!(client.call_rpc("loginReward.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("loginReward.make", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("consume.getInfo", vec![], false).err, "ok");
    // Player spent 1000+ gold on growth.buy + discount.buy -> claim 200-gold consume milestone!
    assert_eq!(client.call_rpc("consume.recieveReward", vec![Value::Int(200)], false).err, "ok");
    assert_eq!(client.call_rpc("recharge.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("recharge.recieveReward", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("activityRechargeReward.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc("activityRechargeReward.recieveReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );

    // `activeTaskShop` (`buy_type = 14`), `activity8Years` (`buy_type = 21`), `activityBattlePass` (`buy_type = 29`)
    assert_eq!(client.call_rpc("activityActiveTaskShop.getTaskInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("activityActiveTaskShop.getShopInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc(
                "pay.instantBuy",
                vec![Value::map([
                    ("pay_id", Value::Int(714)),
                    ("pay_price", Value::Int(25_000)),
                    ("pay_type", Value::String("04".into())),
                    ("buy_type", Value::Int(14)),
                    ("item_id", Value::Int(2)),
                ])],
                false,
            )
            .err,
        "ok"
    );

    assert_eq!(client.call_rpc("activity8Years.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("activity8Years.buyFreeGift", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc(
                "pay.instantBuy",
                vec![Value::map([
                    ("pay_id", Value::Int(721)),
                    ("pay_price", Value::Int(25_000)),
                    ("pay_type", Value::String("04".into())),
                    ("buy_type", Value::Int(21)),
                    ("item_id", Value::Int(1)),
                ])],
                false,
            )
            .err,
        "ok"
    );

    assert_eq!(client.call_rpc("activityBattlePass.getInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc(
                "pay.instantBuy",
                vec![Value::map([
                    ("pay_id", Value::Int(729)),
                    ("pay_price", Value::Int(99_000)),
                    ("pay_type", Value::String("04".into())),
                    ("buy_type", Value::Int(29)),
                    ("item_id", Value::Int(1)),
                ])],
                false,
            )
            .err,
        "ok"
    );

    // `SuperMapDirectRecharge2` (`crossGuildWar` `buy_type = 10` & `tmPay.instantBuy` `buy_type = 27`)
    assert_eq!(client.call_rpc("crossGuildWar.getBaseInfo", vec![], false).err, "ok");
    assert_eq!(
        client
            .call_rpc(
                "pay.instantBuy",
                vec![Value::map([
                    ("pay_id", Value::Int(810)),
                    ("pay_price", Value::Int(25_000)),
                    ("pay_type", Value::String("04".into())),
                    ("buy_type", Value::Int(10)),
                    ("item_id", Value::Int(1)),
                ])],
                false,
            )
            .err,
        "ok"
    );
    let (tm_cgw_envs, tm_cgw_midx, tm_cgw_main) = client.call_rpc_with_raw_ordered(
        "tmPay.instantBuy",
        vec![Value::map([
            ("pay_id", Value::Int(827)),
            ("pay_price", Value::Int(25_000)),
            ("pay_type", Value::String("04".into())),
            ("buy_type", Value::Int(27)),
            ("item_id", Value::Int(1)),
        ])],
        None,
        Some("re.tmCrossGuildWar.buyUpdate"),
    );
    assert_eq!(tm_cgw_main.err, "ok");
    assert!(
        tm_cgw_envs
            .iter()
            .position(|e| e.callback_name.as_deref() == Some("re.tmCrossGuildWar.buyUpdate"))
            .unwrap()
            > tm_cgw_midx
    );

    // =========================================================================
    // 6. `/recharge <nb>` Chat GM Command + VIP 0..16 Progression & Exact `vip.db` Gift Costs
    // =========================================================================
    client.gm("/recharge 1000000");
    let _ = client.drain_pushes();

    let u_vip16 = client.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(
        u_vip16.get_field("vip").and_then(Value::as_i64),
        Some(16),
        "/recharge 1000000 must promote player to VIP 16 per vip.db"
    );
    let pre_accum_nb = client
        .call_rpc("firstGift.getRechargeGold", vec![], false)
        .ret
        .as_i64()
        .unwrap();
    assert!(pre_accum_nb >= 1_000_000);

    // Verify exact `vip.db` gold costs on `user.buyVipGift`:
    // VIP 0 => 88, VIP 8 => 1288, VIP 16 => 6688!
    for (vip_lv, expected_cost) in [(0, 88), (8, 1_288), (16, 6_688)] {
        let g0 = client
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("gold")
            .and_then(Value::as_i64)
            .unwrap();
        let buy_vg = client.call_rpc("user.buyVipGift", vec![Value::Int(vip_lv)], false);
        assert_eq!(buy_vg.err, "ok", "buyVipGift({vip_lv}) failed: {buy_vg:?}");
        let g1 = client
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("gold")
            .and_then(Value::as_i64)
            .unwrap();
        assert_eq!(
            g0 - g1,
            expected_cost,
            "VIP-{vip_lv} gift must cost exact {expected_cost} gold per vip.db"
        );
    }

    // =========================================================================
    // 7. Cold `RunningServer` WAL Restart Persistence
    // =========================================================================
    drop(client);
    server.shutdown();

    let server2 = RunningServer::start(cfg).expect("cold restart server");
    let (mut cold_client, _, _) = wave2_login_and_enter(
        server2.http_addr,
        server2.tcp_addr,
        "events_instant_buy_dev1",
        1,
        "GiaCátLượngEv",
        Some(uid),
    );

    let post_u = cold_client.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(post_u.get_field("vip").and_then(Value::as_i64), Some(16));
    assert_eq!(post_u.get_field("is_recharge").and_then(Value::as_i64), Some(1));
    assert_eq!(
        cold_client
            .call_rpc("firstGift.getRechargeGold", vec![], false)
            .ret
            .as_i64(),
        Some(pre_accum_nb),
        "gold_recharge_accum_all must survive cold WAL restart"
    );

    let post_dd = cold_client.call_rpc("dailyDiscount.getInfo", vec![], false).ret;
    assert_eq!(post_dd.get_field("canDayPreBuy").and_then(val_bool), Some(false));
    assert_eq!(
        post_dd
            .get_field("redeem")
            .and_then(|r| r.get_field("15"))
            .and_then(Value::as_i64),
        Some(1),
        "Shop Ưu Đãi redeem state must survive cold WAL restart"
    );
    assert_eq!(
        post_dd
            .get_field("rechargePointRec")
            .and_then(|r| r.get_field("1"))
            .and_then(Value::as_i64),
        Some(3),
        "Quà Ưu Đãi claimed milestone must survive cold WAL restart"
    );

    let post_aq = cold_client.call_rpc("activityQuarter.getInfo", vec![], false).ret;
    assert!(post_aq.get_field("buyTime").and_then(Value::as_i64).unwrap_or(0) > 0);
    assert!(
        post_aq
            .get_field("rewardRec")
            .and_then(|r| r.get_field("1"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
    );

    let post_mc = cold_client.call_rpc("monthCard.getInfo", vec![], false).ret;
    let mc_entries = match &post_mc {
        Value::Object(m) => m.dynamic_members.len() + m.sealed_members.len(),
        Value::Array { assoc, .. } => assoc.len(),
        _ => 0,
    };
    assert!(
        mc_entries >= 2,
        "Both MonthCard and SupremeCard entries must survive cold WAL restart: {post_mc:?}"
    );

    assert_eq!(
        cold_client.call_rpc("user.buyVipGift", vec![Value::Int(16)], false).err,
        "vip_gift_already_bought",
        "VIP-16 gift purchase state must survive cold WAL restart"
    );

    drop(cold_client);
    server2.shutdown();
}

#[test]
fn issue_10_and_issue_3_login_init_rpcs_db_ids_and_authentic_skills_e2e() {
    let tmp = TempDirGuard::new("issue10_3");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg).expect("start strict RunningServer");
    let ticket = strict_auth_account(server.http_addr, "issue10_acc", "TamQuoc@2026");
    let _pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(server.tcp_addr);

    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Issue10Hero".into())],
                false,
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // 1. Starter bag verification (`item.db` + `timeMachine_item.db`): NO `101101`, all 6 equip slots valid!
    let bag = client.call_rpc("bag.bagInfo", vec![], false).ret;
    for sub in ["arm", "treasure", "item", "fragment", "soul"] {
        if let Some(Value::Object(m)) = bag.get_field(sub) {
            for (_, v) in m.iter() {
                let tid = v.get_field("item_template_id").and_then(Value::as_i64).unwrap_or(0);
                assert_ne!(tid, 101_101, "invalid item_arm 101101 must never appear in bag");
                assert_ne!(tid, 3_100_001, "invalid fragment 3100001 must never appear in bag");
                assert_ne!(tid, 1_200_001, "invalid pill 1200001 must never appear in bag");
            }
        }
    }
    for arm_tid in [112_001i64, 122_001, 132_001, 142_001] {
        assert!(
            find_bag_entry_by_tid(&bag, "arm", arm_tid).is_some(),
            "missing valid starter arm tid={arm_tid}"
        );
    }
    for tr_tid in [182_001i64, 192_001] {
        assert!(
            find_bag_entry_by_tid(&bag, "treasure", tr_tid).is_some(),
            "missing valid starter treasure tid={tr_tid}"
        );
    }

    // 2. `collection.getInfo`, `tmCollection.getInfo`, `collection.getOtherInfo`, `book.getBookInfo`
    for col_rpc in [
        "collection.getInfo",
        "tmCollection.getInfo",
        "collection.getOtherInfo",
        "book.getBookInfo",
    ] {
        let col = client.call_rpc(col_rpc, vec![], false);
        assert_eq!(col.err, "ok", "{col_rpc} failed");
        for cat in ["1", "2", "3", "4", "5", "6", "7", "8"] {
            assert!(
                col.ret.get_field(cat).is_some(),
                "{col_rpc} missing category {cat}"
            );
        }
        let srs = col.ret.get_field("scoreRewardStatus").expect("scoreRewardStatus");
        for p in ["page_1", "page_2", "page_3", "page_4", "page_5"] {
            assert!(srs.get_field(p).is_some(), "{col_rpc} missing {p}");
        }
        assert_eq!(col.ret.get_field("likedNum").and_then(Value::as_i64), Some(0));
        assert_eq!(col.ret.get_field("todayLikeNum").and_then(Value::as_i64), Some(0));
    }

    // 3. Shop RPCs (`shop.getInfo`, `tmShop.getInfo`, `shop.getShopInfo`, `arenashop`, `soulshop`, `mysteryshop`)
    // Verify 2D `va_shop` (`[ [ {idx, id, num}, ... ] ]`) and integer `goods_key = 0` on real shops!
    for (shop_rpc, args) in [
        ("shop.getInfo", vec![Value::Int(2)]),
        ("tmShop.getInfo", vec![Value::Int(7)]),
        ("shop.getShopInfo", vec![]),
        ("arenashop.getShopInfo", vec![]),
        ("soulshop.getShopInfo", vec![]),
        ("mysteryshop.getShopInfo", vec![]),
    ] {
        let s = client.call_rpc(shop_rpc, args, false);
        assert_eq!(s.err, "ok", "{shop_rpc} failed");
        assert_eq!(s.ret.get_field("goods_key").and_then(Value::as_i64), Some(0));
        let Some(Value::Array { dense: groups, .. }) = s.ret.get_field("va_shop") else {
            panic!("{shop_rpc} va_shop must be outer dense array");
        };
        assert!(!groups.is_empty(), "{shop_rpc} va_shop must have group[0]");
        let Value::Array { dense: items, .. } = &groups[0] else {
            panic!("{shop_rpc} va_shop[1] must be inner dense array of item tables");
        };
        assert!(!items.is_empty());
        assert!(items[0].get_field("idx").and_then(Value::as_i64).is_some());
        assert!(items[0].get_field("id").and_then(Value::as_i64).is_some());
        assert!(items[0].get_field("num").and_then(Value::as_i64).is_some());
    }

    // 4. `sign.getInfo` (`rechargeRmb`), `dota.getInfo` & `discover.getRewardCity` (`elite_max_layer`),
    // `achievements.getShowAchievements`, `raffle.getInfo`, `praise.getPraiseInfo`, `lordwar.*`,
    // `crossClanBattle.*`, `awakeCopy.getAwakeCopyInfo`, `activityRechargeRebate.getInfo`,
    // `brochureStrategy.getInfo`, `dailyDiscount.getInfo`, `shareInvite.getInfo`, `activityBinding.getInfo`
    let sign = client.call_rpc("sign.getInfo", vec![], false).ret;
    assert_eq!(sign.get_field("rechargeRmb").and_then(Value::as_i64), Some(0));
    assert!(sign.get_field("va_recharge_sign").is_some());

    let dota = client.call_rpc("dota.getInfo", vec![], false).ret;
    assert_eq!(dota.get_field("elite_max_layer").and_then(Value::as_i64), Some(0));

    let disc = client.call_rpc("discover.getRewardCity", vec![], false).ret;
    assert_eq!(disc.get_field("elite_max_layer").and_then(Value::as_i64), Some(0));

    let ach = client.call_rpc("achievements.getShowAchievements", vec![], false).ret;
    assert!(ach.get_field("achievements").is_some());
    assert!(ach.get_field("have_receive").is_some());

    let raf = client.call_rpc("raffle.getInfo", vec![], false).ret;
    assert!(raf.get_field("raffle").is_some());
    assert!(raf.get_field("hot_raffle").is_some());
    assert!(raf.get_field("red_raffle").is_some());

    let praise = client.call_rpc("praise.getPraiseInfo", vec![], false).ret;
    assert_eq!(praise.get_field("praise_num").and_then(Value::as_i64), Some(0));
    assert!(praise.get_field("va_praise").is_some());

    let lw_prom = client.call_rpc("lordwar.getPromotionInfo", vec![], false).ret;
    assert_eq!(lw_prom.get_field("round").and_then(Value::as_i64), Some(0));
    let lw_lord = client.call_rpc("lordwar.getLordInfo", vec![], false).ret;
    assert_eq!(lw_lord.get_field("ret").and_then(Value::as_str), Some("no"));
    assert_eq!(lw_lord.get_field("round").and_then(Value::as_i64), Some(0));

    let cc_info = client.call_rpc("crossClanBattle.getInfo", vec![], false).ret;
    assert_eq!(cc_info.get_field("ret").and_then(Value::as_str), Some("no"));
    assert_eq!(cc_info.get_field("round").and_then(Value::as_i64), Some(0));
    let cc_prom = client.call_rpc("crossClanBattle.getPromotionInfo", vec![], false).ret;
    assert!(cc_prom.get_field("arrProGuild").is_some());
    assert_eq!(cc_prom.get_field("round").and_then(Value::as_i64), Some(0));

    let awake_cp = client.call_rpc("awakeCopy.getAwakeCopyInfo", vec![], false).ret;
    assert!(awake_cp.get_field("pass_str").is_some());
    assert_eq!(awake_cp.get_field("last_attack_num").and_then(Value::as_i64), Some(3));

    let rebate = client.call_rpc("activityRechargeRebate.getInfo", vec![], false).ret;
    assert_eq!(rebate.as_str(), Some("activity_close"));

    let broch = client.call_rpc("brochureStrategy.getInfo", vec![], false).ret;
    assert_eq!(broch.get_field("brochure_strategy_level").and_then(Value::as_i64), Some(1));
    assert!(broch.get_field("va_brochure_strategy").is_some());
    assert!(broch.get_field("va_get_brochure_strategy").is_some());

    let dd = client.call_rpc("dailyDiscount.getInfo", vec![], false).ret;
    assert!(dd.get_field("productBuy").is_some());
    assert!(dd.get_field("rechargePointRec").is_some());

    let si = client.call_rpc("shareInvite.getInfo", vec![], false).ret;
    assert!(si.get_field("va_rec_share").is_some());
    assert!(si.get_field("va_rec_invite").is_some());

    let bind = client.call_rpc("activityBinding.getInfo", vec![], false).ret;
    assert_eq!(bind.get_field("isOpen"), Some(&Value::Bool(false)));

    let gaa = client.call_rpc("godAnimalAdventure.getInfo", vec![], false).ret;
    assert_eq!(gaa.as_str(), Some("not open"));

    // 5. `formation.getSquad` / `formation.getHeroes` / `formation.getExtra` hid consistency with `hero.getAllHeroes`
    let all_heroes = client.call_rpc("hero.getAllHeroes", vec![], false).ret;
    for f_rpc in ["formation.getSquad", "formation.getHeroes", "formation.getExtra"] {
        let f_res = client.call_rpc(f_rpc, vec![], false);
        assert_eq!(f_res.err, "ok", "{f_rpc} failed");
        let Value::Array { dense: slots, .. } = f_res.ret else {
            panic!("{f_rpc} must return dense array");
        };
        for slot_val in slots {
            let hid = slot_val.as_i64().unwrap_or(0);
            if hid > 0 {
                assert!(
                    all_heroes.get_field(&hid.to_string()).is_some(),
                    "{f_rpc} returned dangling hid={hid} missing from hero.getAllHeroes"
                );
            }
        }
    }

    // 6. Issue #3: Grant standard-only `6101` (`Tôn-Trương Liêu`) & missing-skill `283` (`Vương Việt`),
    // deploy them, and verify `copy.attack` emits `6610102/6610101` and safe fallback `1001/2001`!
    let _ = client.call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/level 50".into())], false);
    let _ = client.call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/hero 6101".into())], false);
    let _ = client.call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/hero 283".into())], false);
    let heroes_now = client.call_rpc("hero.getAllHeroes", vec![], false).ret;
    let mut hid_6101 = 0i64;
    let mut hid_283 = 0i64;
    if let Value::Object(m) = heroes_now {
        for (k, v) in m.iter() {
            match v.get_field("htid").and_then(Value::as_i64) {
                Some(6101) => hid_6101 = k.parse().unwrap(),
                Some(283) => hid_283 = k.parse().unwrap(),
                _ => {}
            }
        }
    }
    assert!(hid_6101 > 0 && hid_283 > 0);
    assert_eq!(
        client
            .call_rpc(
                "formation.setHeroToPosition",
                vec![Value::Int(hid_6101 as i32), Value::Int(4)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "formation.setHeroToPosition",
                vec![Value::Int(hid_283 as i32), Value::Int(5)],
                false,
            )
            .err,
        "ok"
    );

    let atk = client
        .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_101)], false)
        .ret;
    let team1 = atk
        .get_field("battleInfo")
        .and_then(|b| b.get_field("arrTeam1"))
        .and_then(|t| match t {
            Value::Array { dense, .. } => dense.first(),
            other => other.get_field("1"),
        })
        .and_then(|u| u.get_field("arrHero"))
        .unwrap();
    let mut saw_6101 = false;
    let mut saw_283 = false;
    if let Value::Object(units) = team1 {
        for (_, u) in units.iter() {
            let u_htid = u.get_field("htid").and_then(Value::as_i64).unwrap_or(0);
            let n_sid = u.get_field("normalSkill").and_then(Value::as_i64).unwrap_or(0) as u32;
            let r_sid = u.get_field("rageSkill").and_then(Value::as_i64).unwrap_or(0) as u32;
            assert!(gserver_data::is_validated_skill_id(n_sid), "unvalidated normalSkill={n_sid}");
            assert!(gserver_data::is_validated_skill_id(r_sid), "unvalidated rageSkill={r_sid}");
            if u_htid == 6101 {
                assert_eq!((n_sid, r_sid), (6610102, 6610101));
                saw_6101 = true;
            } else if u_htid == 283 {
                assert_eq!((n_sid, r_sid), (gserver_data::FALLBACK_NORMAL_SKILL_ID, gserver_data::FALLBACK_RAGE_SKILL_ID));
                saw_283 = true;
            }
        }
    }
    assert!(saw_6101 && saw_283, "both 6101 and 283 must appear in battle team1");

    drop(client);
    server.shutdown();
}

#[test]
fn m3_core_gameplay_hardening_all_rpcs_dual_socket_and_wal_restart_e2e() {
    let tmp = TempDirGuard::new("m3_hardening");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict RunningServer");
    let (http_addr, tcp_addr) = (server.http_addr, server.tcp_addr);

    let ticket = strict_auth_guest(http_addr, "m3_player_alpha");
    let pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("M3HaoKiet".into())],
                false
            )
            .err,
        "ok"
    );
    let summary = client.call_rpc("user.getUserBeforLogin", vec![], false);
    let uid = summary
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .expect("uid") as u64;
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // Task 1, 2, 3: Stat keys, authentic monster skills, & battleInfo.extraMonster
    assert_eq!(
        client
            .call_rpc(
                "copy.attack",
                vec![Value::Int(1001), Value::Int(100_101)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("copy.pass", vec![Value::Int(1001), Value::Int(100_101)], false)
            .err,
        "ok"
    );
    let atk2 = client.call_rpc(
        "copy.attack",
        vec![Value::Int(1001), Value::Int(100_102)],
        false,
    );
    assert_eq!(atk2.err, "ok");
    let bi2 = atk2.ret.get_field("battleInfo").expect("battleInfo");
    let extra2 = bi2.get_field("extraMonster").expect("extraMonster");
    let em_92 = extra2.get_field("10010292").expect("extraMonster 10010292");
    assert_eq!(em_92.get_field("normalSkill").and_then(Value::as_i64), Some(40302));
    assert_eq!(em_92.get_field("rageSkill").and_then(Value::as_i64), Some(93));
    for stat_key in [
        "hpBase",
        "meleeAtkBase",
        "magicAtkBase",
        "meleeDefBase",
        "magicDefBase",
        "generalAtkBase",
        "speedBase",
        "initRage",
        "rageTop",
        "finalDamage",
        "hit",
        "crit",
    ] {
        assert!(em_92.get_field(stat_key).is_some(), "missing PropertyKey {stat_key}");
    }
    assert!(em_92.get_field("1").is_none(), "numeric PropertyKey '1' must not be emitted");

    // Task 4: Dynamic switchfunc.getSwitch + tmSwitchFunc.getSwitch + brochure_strategy_level=1
    let sw_lv10 = client.call_rpc("switchfunc.getSwitch", vec![], false);
    assert_eq!(sw_lv10.err, "ok");
    let _ = client.call_rpc(
        "chat.sendWorld",
        vec![Value::Int(1), Value::String("/level 85".into())],
        false,
    );
    let sw_lv85 = client.call_rpc("switchfunc.getSwitch", vec![], false);
    assert_eq!(sw_lv85.err, "ok");
    let Value::Array { dense: sw_arr, .. } = sw_lv85.ret else {
        panic!("switchfunc.getSwitch must return dense array");
    };
    let sw_set: std::collections::BTreeSet<i64> =
        sw_arr.iter().filter_map(Value::as_i64).collect();
    assert!(sw_set.contains(&46), "NODE_46 (CopySweep, req Lv18) must unlock at Lv85");
    assert!(sw_set.contains(&133), "NODE_133 (RoyalCity, req Lv80) must unlock at Lv85");

    let tm_sw = client.call_rpc("tmSwitchFunc.getSwitch", vec![], false);
    assert_eq!(tm_sw.err, "ok");

    let broch = client.call_rpc("brochureStrategy.getInfo", vec![], false);
    assert_eq!(
        broch.ret.get_field("brochure_strategy_level").and_then(Value::as_i64),
        Some(1)
    );

    // Task 5: RoyalCity actual bound TCP port + dual-socket login + barrage.sendBarrage
    let host_res = client.call_rpc("imperialcity.getImperialCityHost", vec![], false);
    assert_eq!(host_res.err, "ok");
    assert_eq!(
        host_res.ret.get_field("port").and_then(Value::as_i64),
        Some(i64::from(tcp_addr.port()))
    );
    let mut rc_sock = StrictWireClient::connect(tcp_addr);
    let rc_login = rc_sock.call_rpc(
        "imperialcity.login",
        vec![Value::String("game2900161".into()), Value::String(pid.clone())],
        false,
    );
    assert_eq!(rc_login.err, "ok");
    assert_eq!(rc_login.ret.get_field("ret").and_then(Value::as_str), Some("ok"));
    assert_eq!(
        rc_sock
            .call_rpc("imperialcity.enter", vec![Value::Int(100), Value::Int(100)], false)
            .err,
        "ok"
    );
    assert_eq!(
        rc_sock
            .call_rpc("barrage.set", vec![Value::Bool(true), Value::Int(1)], false)
            .ret,
        Value::Bool(true)
    );
    let b_send = rc_sock.call_rpc(
        "barrage.sendBarrage",
        vec![Value::Int(1), Value::String("Hello M3 Barrage".into())],
        false,
    );
    assert_eq!(b_send.err, "ok");
    assert_eq!(b_send.ret, Value::Bool(true));
    assert!(
        rc_sock
            .drain_pushes()
            .iter()
            .any(|p| p.callback_name.as_deref() == Some("re.barrage.sendmessage")),
        "barrage.sendBarrage must push re.barrage.sendmessage"
    );
    assert_eq!(
        rc_sock
            .call_rpc("barrage.leaveRoom", vec![], false)
            .ret,
        Value::Bool(true)
    );
    drop(rc_sock);
    // Primary socket must still remain alive and responsive after RoyalCity socket disconnects!
    assert_eq!(client.call_rpc("user.getUser", vec![], false).err, "ok");

    // Task 6: arena.quickChallenge +1 fix (`[my_pos, target_pos, target_uid, bPassFight]`)
    let ent_before = client.call_rpc("arena.enterArena", vec![], false);
    assert_eq!(ent_before.err, "ok");
    let my_pos = ent_before.ret.get_field("position").and_then(Value::as_i64).unwrap_or(16);
    let atk_before = ent_before.ret.get_field("attack_num").and_then(Value::as_i64).unwrap_or(0);
    let qc = client.call_rpc(
        "arena.quickChallenge",
        vec![
            Value::Int(my_pos as i32),
            Value::Int(15),
            Value::Int(15),
            Value::Bool(true),
        ],
        false,
    );
    assert_eq!(qc.err, "ok");
    let ent_after_qc = client.call_rpc("arena.enterArena", vec![], false);
    assert_eq!(
        ent_after_qc.ret.get_field("attack_num").and_then(Value::as_i64),
        Some(atk_before + 1),
        "arena.quickChallenge must increment attack_num by exactly 1, never +5"
    );

    // Task 7: Mutate Arena, Mail, Reward, Shop, Online, DailyTask before cold restart
    assert_eq!(
        client
            .call_rpc("arena.challenge", vec![Value::Int(my_pos as i32), Value::Int(15)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("arena.fetchChallengeNumReward", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    let mail_send = client.call_rpc(
        "mail.sendMail",
        vec![
            Value::Int(uid as i32),
            Value::String("M3WAL".into()),
            Value::String("Persisted body".into()),
        ],
        false,
    );
    assert_eq!(mail_send.err, "ok");
    let sent_mid = mail_send.ret.get_field("mid").and_then(Value::as_i64).unwrap();
    assert_eq!(
        client
            .call_rpc("reward.giftByCode", vec![Value::String("GSERVERVIP888".into())], false)
            .err,
        "ok"
    );
    let sh_info = client.call_rpc("shop.getInfo", vec![Value::Int(1)], false);
    let sh_gk = sh_info
        .ret
        .get_field("goods_key")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .to_string();
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![Value::Int(1), Value::String(sh_gk), Value::Int(1), Value::Int(101), Value::Int(1)],
                false
            )
            .err,
        "ok"
    );
    let _ = client.call_rpc(
        "chat.sendWorld",
        vec![Value::Int(1), Value::String("/copper 100000".into())],
        false,
    );
    assert_eq!(
        client.call_rpc("dailytask.receiveTask", vec![Value::Int(1)], false).err,
        "ok"
    );

    // Task 8: TimeMachine + Evaluate + Forge + Exchange + Arena extra + Activities + OnlineFestival
    let tm_ent = client.call_rpc("tmUser.enter", vec![], false);
    assert_eq!(tm_ent.err, "ok");
    assert_eq!(tm_ent.ret.get_field("ret").and_then(Value::as_str), Some("ok"));
    assert!(tm_ent.ret.get_field("level").is_some());
    assert_eq!(client.call_rpc("tmTimeMachine.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("timeMachineCopy.getStronghRecord", vec![Value::Int(1001), Value::Int(100101)], false).err, "ok");
    assert_eq!(client.call_rpc("timeMachineArena.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("timeMachineArena.enter", vec![], false).ret.as_str(), Some("ok"));
    assert_eq!(client.call_rpc("timeMachineTreasureBox.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("tmProgress.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("tmHeroTitle.getAllHeroTitle", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("tmPlayerTitle.getAllPlayerTitle", vec![], false).err, "ok");

    assert_eq!(client.call_rpc("onlineFestival.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("onlineFestival.receive", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("onlineFestivalReset.getInfo", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("onlineFestivalReset.receive", vec![Value::Int(1)], false).err, "ok");

    let ev_id = client
        .call_rpc(
            "evaluate.doEvaluate",
            vec![Value::Int(201), Value::String("Triệu Vân quá mạnh".into())],
            false,
        )
        .ret
        .as_i64()
        .expect("eval id");
    assert_eq!(
        client.call_rpc("evaluate.praise", vec![Value::Int(ev_id as i32)], false).ret.as_str(),
        Some("ok")
    );
    assert_eq!(
        client.call_rpc("evaluate.negative", vec![Value::Int(ev_id as i32)], false).ret.as_str(),
        Some("ok")
    );
    let ev_list = client.call_rpc("evaluate.getHeroEvaluate", vec![Value::Int(201)], false);
    assert_eq!(ev_list.err, "ok");
    assert!(ev_list.ret.get_field("hotEvaluate").is_some());

    // Forge & Exchange (`armWashCancel`, `armWashTransfer`, `upgradeRune`, Pet, GodAnimal, `exchangeAwake`, `composeHeroLegend`, `quickComposeYanWuSoul`)
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/item 100001 1".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/item 100002 1".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/item 400001 1".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/item 600001 1".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/item 3700001 30".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/item 4100001 3".into())], false)
            .err,
        "ok"
    );
    let bag_now = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let (_arm1_gid, arm1_raw) = find_bag_entry_by_tid(&bag_now, "arm", 100_001).expect("arm1");
    let (_arm2_gid, arm2_raw) = find_bag_entry_by_tid(&bag_now, "arm", 100_002).expect("arm2");
    let (_pet1_gid, pet1_raw) = find_bag_entry_by_tid(&bag_now, "pet", 400_001).expect("pet1");
    let (_ga1_gid, ga1_raw) = find_bag_entry_by_tid(&bag_now, "god_animal", 600_001).expect("ga1");
    let arm1_id = arm1_raw as i32;
    let arm2_id = arm2_raw as i32;
    let pet1_id = pet1_raw as i32;
    let ga1_id = ga1_raw as i32;

    assert_eq!(client.call_rpc("forge.armWashRefresh", vec![Value::Int(arm1_id)], false).err, "ok");
    assert_eq!(client.call_rpc("forge.armWashCancel", vec![Value::Int(arm1_id)], false).ret.as_str(), Some("ok"));
    assert_eq!(client.call_rpc("forge.armWashRefresh", vec![Value::Int(arm1_id)], false).err, "ok");
    assert_eq!(client.call_rpc("forge.armWashApply", vec![Value::Int(arm1_id)], false).err, "ok");
    assert_eq!(client.call_rpc("forge.armWashTransfer", vec![Value::Int(arm1_id), Value::Int(arm2_id)], false).ret.as_str(), Some("ok"));
    assert_eq!(client.call_rpc("forge.upgradeRune", vec![Value::Int(arm1_id)], false).ret.as_str(), Some("ok"));
    assert!(client.call_rpc("forge.reinforcePet", vec![Value::Int(pet1_id), Value::Int(1)], false).ret.get_field("newlv").is_some());
    assert!(client.call_rpc("forge.upgradePet", vec![Value::Int(pet1_id)], false).ret.as_i64().is_some());
    assert_eq!(client.call_rpc("forge.breakPet", vec![Value::Int(pet1_id)], false).ret.as_str(), Some("ok"));
    assert!(client.call_rpc("forge.reinforceGodAnimal", vec![Value::Int(ga1_id), Value::Int(1)], false).ret.get_field("newlv").is_some());
    assert!(client.call_rpc("forge.upgradeGodAnimal", vec![Value::Int(ga1_id), Value::Int(1)], false).ret.get_field("newlv").is_some());
    assert_eq!(client.call_rpc("forge.upgradeStarGodAnimal", vec![Value::Int(ga1_id)], false).ret.as_str(), Some("ok"));

    assert_eq!(client.call_rpc("exchange.composeHeroLegend", vec![Value::Int(3_700_001), Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("exchange.quickComposeYanWuSoul", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("exchange.exchangeAwake", vec![Value::Int(300_001)], false).err, "ok");

    assert_eq!(client.call_rpc("arena.refreshPlayerList", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("arena.clearFightCd", vec![], false).err, "ok");
    assert_eq!(client.call_rpc("arena.buyAddedChallenge", vec![Value::Int(1)], false).err, "ok");
    assert_eq!(client.call_rpc("arena.sendRankReward", vec![], false).err, "ok");

    for act_rpc in [
        "activityLimit.getInfo",
        "activityRechargeDouble.getInfo",
        "activityRechargeGift.getInfo",
        "activityDailyFundDraw.getInfo",
        "activity9Years.getInfo",
        "activityHeroesTreasure.getInfo",
        "activityPowerWheel.getInfo",
        "activitySecretEdict.getInfo",
        "activityActiveTaskShop.getInfo",
    ] {
        let r = client.call_rpc(act_rpc, vec![], false);
        assert_eq!(r.err, "ok", "{act_rpc} failed");
    }

    drop(client);
    server.shutdown();

    // Cold WAL Restart: Verify Arena, Mail, Reward, Shop, DailyTask all survived!
    let server2 = RunningServer::start(cfg).expect("cold restart server");
    let ticket2 = strict_auth_guest(server2.http_addr, "m3_player_alpha");
    let mut client2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        client2
            .call_rpc("user.login", vec![ticket2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client2
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    let post_arena = client2.call_rpc("arena.enterArena", vec![], false).ret;
    assert_eq!(post_arena.get_field("position").and_then(Value::as_i64), Some(15), "Arena pos must survive cold restart");
    assert_eq!(
        client2
            .call_rpc("arena.fetchChallengeNumReward", vec![Value::Int(1)], false)
            .err,
        "already_claimed",
        "Arena claimed_num_rewards must survive cold restart"
    );

    let post_mails = client2.call_rpc("mail.getMailBoxList", vec![], false).ret;
    let Value::Array { dense: mail_arr, .. } = post_mails else {
        panic!("mail list must be array");
    };
    assert!(
        mail_arr.iter().any(|m| m.get_field("mid").and_then(Value::as_i64) == Some(sent_mid)),
        "sent mail must survive cold restart"
    );

    assert_eq!(
        client2
            .call_rpc("reward.giftByCode", vec![Value::String("GSERVERVIP888".into())], false)
            .err,
        "already_redeemed",
        "redeemed gift code must survive cold restart"
    );

    let post_shop = client2.call_rpc("shop.getInfo", vec![Value::Int(1)], false).ret;
    let bought_persisted = post_shop
        .get_field("goods_list")
        .and_then(|gl| gl.get_field("1"))
        .and_then(|o| o.get_field("num"))
        .and_then(Value::as_i64);
    assert_eq!(bought_persisted, Some(1), "shop bought count must survive cold restart");

    assert_eq!(
        client2.call_rpc("dailytask.receiveTask", vec![Value::Int(1)], false).err,
        "task_already_claimed",
        "daily task claimed status must survive cold restart"
    );
    assert_eq!(
        client2.call_rpc("onlineFestival.receive", vec![Value::Int(1)], false).err,
        "invalid_parameter:already_claimed",
        "onlineFestival claimed tier must survive cold restart"
    );

    drop(client2);
    server2.shutdown();
}

#[test]
fn m3_iter2_timers_babel_recover_reward_and_lv1_to_lv90_essential_rpcs_strict_all() {
    let tmp = TempDirGuard::new("m3_iter2_strict_all");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict_all server");
    let ticket = strict_auth_account(server.http_addr, "m3_iter2_acc", "TamQuoc@2026");
    let _pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(server.tcp_addr);

    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter2Hero".into())],
                false,
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // 1. Lv10: classicWar.getClassicWarInfo must already succeed under --strict-all (no unsupported_method!)
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/level 10".into())], false)
            .err,
        "ok"
    );
    let cw10 = client.call_rpc("classicWar.getClassicWarInfo", vec![], false);
    assert_eq!(cw10.err, "ok");
    assert_eq!(cw10.ret.get_field("ret").and_then(Value::as_str), Some("ok"));
    assert_eq!(
        cw10.ret
            .get_field("myTeamInfo")
            .and_then(|m| m.get_field("ret"))
            .and_then(Value::as_str),
        Some("no")
    );

    // 2. Lv18: verify user.getUser normalized timestamps & switchfunc progression
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/level 18".into())], false)
            .err,
        "ok"
    );
    let u18 = client.call_rpc("user.getUser", vec![], false);
    assert_eq!(u18.err, "ok");
    let srv_time = u18.time.unwrap_or(0) as u64;
    assert!(srv_time > 1_795_500_000);

    // 3. Lv50: Rebel timer, Shop free-refresh timer, Arena reward_time, BabelTower valid NPCs, recoverReward.*
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/level 50".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/gold 50000".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/copper 2000000".into())], false)
            .err,
        "ok"
    );

    // Rebel timer normalization: 0 <= srv_time - last_recovery_time < 3600
    let rebel_env = client.call_rpc("rebel.getRebelInfo", vec![], false);
    assert_eq!(rebel_env.err, "ok");
    let rebel_now = rebel_env.time.unwrap() as u64;
    let lrt = rebel_env
        .ret
        .get_field("last_recovery_time")
        .and_then(Value::as_i64)
        .expect("last_recovery_time") as u64;
    assert!(
        rebel_now >= lrt && rebel_now - lrt < 3_600,
        "RebelData timer interval (3600 - (now - lrt)) must be > 0; now={rebel_now}, lrt={lrt}"
    );

    // Shop free-refresh cooldown: refresh once on Shop 10 (free_num < 10) -> last_free_num_time + 7200 - now > 0
    assert_eq!(
        client.call_rpc("shop.getInfo", vec![Value::Int(10)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("shop.refresh", vec![Value::Int(10)], false).err,
        "ok"
    );
    let shop_env = client.call_rpc("shop.getInfo", vec![Value::Int(10)], false);
    assert_eq!(shop_env.err, "ok");
    let shop_now = shop_env.time.unwrap() as u64;
    let free_num = shop_env.ret.get_field("free_num").and_then(Value::as_i64).unwrap();
    let lft = shop_env
        .ret
        .get_field("last_free_num_time")
        .and_then(Value::as_i64)
        .unwrap() as u64;
    assert_eq!(free_num, 9);
    assert!(
        lft + 7_200 > shop_now,
        "BaseShopData:getAutoFreeLessTime() must be > 0; lft={lft}, now={shop_now}"
    );

    // Arena reward_time initialized to current epoch, never stale 1_795_400_000
    let arena_env = client.call_rpc("arena.getArenaInfo", vec![], false);
    assert_eq!(arena_env.err, "ok");
    let reward_time = arena_env
        .ret
        .get_field("reward_time")
        .and_then(Value::as_i64)
        .unwrap() as u64;
    assert_ne!(reward_time, 1_795_400_000);
    assert!(reward_time >= srv_time.saturating_sub(10));

    // BabelTower valid NPC IDs in 1..=371 (38, 46, 74 instead of 1011, 1013, 1021)
    let babel_env = client.call_rpc("babeltower.getBabeltowerInfo", vec![], false);
    assert_eq!(babel_env.err, "ok");
    let npc_info = babel_env
        .ret
        .get_field("floorInfo")
        .and_then(|f| f.get_field("npcInfo"))
        .expect("floorInfo.npcInfo");
    let npc3 = npc_info.get_field("3").and_then(|n| n.get_field("npc")).and_then(Value::as_i64);
    let npc4 = npc_info.get_field("4").and_then(|n| n.get_field("npc")).and_then(Value::as_i64);
    let npc5 = npc_info.get_field("5").and_then(|n| n.get_field("npc")).and_then(Value::as_i64);
    assert_eq!((npc3, npc4, npc5), (Some(38), Some(46), Some(74)));

    // DotaTower normal cap 270
    assert_eq!(
        client.call_rpc("dota.attack", vec![Value::Int(270)], false).err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("dota.attack", vec![Value::Int(271)], false).err,
        "invalid_tower_layer"
    );

    // FindBack (`recoverReward.*`): getInfo -> recover (type 1) -> recoverAll (type 2) -> persisted empty
    let fb_info = client.call_rpc("recoverReward.getInfo", vec![], false);
    assert_eq!(fb_info.err, "ok");
    let Value::Array { dense: ref fb_rows, .. } = fb_info.ret else {
        panic!("recoverReward.getInfo must return dense array");
    };
    assert_eq!(fb_rows.len(), 3);
    assert_eq!(
        client
            .call_rpc("recoverReward.recover", vec![Value::Int(1), Value::Int(1)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc(
                "recoverReward.recoverAll",
                vec![Value::Int(2), Value::dense_array(vec![Value::Int(4), Value::Int(5)])],
                false,
            )
            .ret
            .as_str(),
        Some("ok")
    );
    let fb_after = client.call_rpc("recoverReward.getInfo", vec![], false);
    assert_eq!(fb_after.err, "ok");
    assert_eq!(fb_after.ret, Value::empty_array());

    // 4. Lv80 & Lv90: Sweep ALL 33+ MainProxy:essentialData() RPCs under --strict-all (ZERO unsupported_method!)
    for lv in [50i32, 80, 90] {
        assert_eq!(
            client
                .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String(format!("/level {lv}"))], false)
                .err,
            "ok"
        );
        let sw = client.call_rpc("switchfunc.getSwitch", vec![], false);
        assert_eq!(sw.err, "ok");
    }

    let essential_rpcs: &[(&str, Vec<Value>)] = &[
        ("classicWar.getClassicWarInfo", vec![]),
        ("recoverReward.getInfo", vec![]),
        ("activityFestivalCouplet.getInfo", vec![]),
        ("kingRoad.getInfo", vec![]),
        ("guild.getMemberInfo", vec![Value::Int(uid as i32)]),
        ("guild.getGuildList", vec![Value::Int(0), Value::Int(10)]),
        ("mine.getSelfInfo", vec![]),
        ("mine.getMyPageInfo", vec![Value::Int(1), Value::Int(1001)]),
        ("mine.getPageInfo", vec![Value::dense_array(vec![Value::Int(1001)])]),
        ("mine.getTechInfo", vec![]),
        ("guildarmy.getInfo", vec![Value::empty_array()]),
        ("celebration.getInfo", vec![]),
        ("activityFestivalFireworks.getInfo", vec![]),
        ("worldarena.getWorldArenaState", vec![]),
        ("book.getAllData", vec![Value::String("spirit".into())]),
        ("book.getAllData", vec![Value::String("godarm".into())]),
        ("book.getAllData", vec![Value::String("pet".into())]),
        ("book.getBaseData", vec![Value::String("godanimal".into())]),
        ("book.getBaseData", vec![Value::String("brochure".into())]),
        ("passcity.getInfo", vec![]),
        ("crossClanBattle.getMyInfo", vec![Value::Int(uid as i32)]),
        ("heroLegend.getInfo", vec![]),
        ("heroLegendCopy.getList", vec![]),
        ("worldTrinity.getNoticeInfo", vec![]),
        ("worldRank.getInfo", vec![Value::Int(1)]),
        ("starSoul.getStarSoul", vec![]),
        ("worldperson.getInfo", vec![]),
        ("godarmMonster.getInfo", vec![]),
        ("survival.getInfo", vec![]),
        ("contest.getContestInfo", vec![]),
        ("worldMine.getMyInfo", vec![]),
        ("animalCopy.getInfo", vec![]),
        ("trialRoad.getInfo", vec![]),
        ("brochureCopy.getInfo", vec![]),
        ("activityDiagramsWheel.getInfo", vec![]),
        ("happyLottery.getInfo", vec![]),
        ("activityMonsterNian.getInfo", vec![]),
        ("activity3KCelebration.getInfo", vec![]),
        ("activityBack.getInfo", vec![]),
        ("activityFestivalCeremony.getInfo", vec![]),
        ("activitySaveGoldExchange.getInfo", vec![]),
    ];

    for (method, args) in essential_rpcs {
        let resp = client.call_rpc(method, args.clone(), false);
        assert_ne!(
            resp.err, "unsupported_method",
            "{method} returned unsupported_method under --strict-all"
        );
        assert_eq!(resp.err, "ok", "{method} failed with err={}", resp.err);
    }

    // Spot-check critical Lua parseData schema contracts on responses
    let tr = client.call_rpc("trialRoad.getInfo", vec![], false).ret;
    assert_eq!(tr.get_field("errCode").and_then(Value::as_str), Some("ok"));
    assert!(tr.get_field("va_task").and_then(|t| t.get_field("typeData")).is_some());
    assert!(tr.get_field("va_task").and_then(|t| t.get_field("rewardData")).is_some());

    let cp = client.call_rpc("activityFestivalCouplet.getInfo", vec![], false).ret;
    assert_eq!(cp.get_field("reward").and_then(Value::as_i64), Some(0));
    assert!(cp.get_field("today").is_some());

    let gd = client.call_rpc("guild.getMemberInfo", vec![Value::Int(uid as i32)], false).ret;
    assert_eq!(gd.as_str(), Some("not_In_Guild"));

    let pc = client.call_rpc("passcity.getInfo", vec![], false).ret;
    assert!(pc.get_field("va_team").and_then(|t| t.get_field("arrHero")).is_some());

    drop(client);
    server.shutdown();

    // 5. Cold WAL restart: recoverReward claimed state & shop free_num must persist!
    let server2 = RunningServer::start(cfg).expect("cold restart server");
    let ticket2 = strict_auth_account(server2.http_addr, "m3_iter2_acc", "TamQuoc@2026");
    let mut client2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        client2
            .call_rpc("user.login", vec![ticket2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client2
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let fb_cold = client2.call_rpc("recoverReward.getInfo", vec![], false);
    assert_eq!(fb_cold.err, "ok");
    assert_eq!(fb_cold.ret, Value::empty_array());
    let shop_cold = client2.call_rpc("shop.getInfo", vec![Value::Int(10)], false);
    assert_eq!(shop_cold.err, "ok");
    assert_eq!(shop_cold.ret.get_field("free_num").and_then(Value::as_i64), Some(9));
    drop(client2);
    server2.shutdown();
}

fn val_dense(v: &Value) -> Option<&[Value]> {
    match v {
        Value::Array { dense, .. } => Some(dense.as_slice()),
        _ => None,
    }
}

#[test]
fn m3_iter3_time_machine_and_dota_strict_all() {
    let tmp = TempDirGuard::new("m3_iter3_tm_strict_all");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict_all server");
    let ticket = strict_auth_account(server.http_addr, "m3_iter3_acc", "TamQuoc@2026");
    let pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(server.tcp_addr);

    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter3TM".into())],
                false,
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    for cmd in [
        "/level 90",
        "/gold 100000",
        "/copper 500000",
        "/item 19178 800",
        "/item 19186 2",
    ] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(cmd.into())],
                    false,
                )
                .err,
            "ok"
        );
    }

    // 1. Boot-blocking MainScene_TM RPCs under --strict-all
    // Finding 3: HeroBookEngine excludes protagonist `1`/`2` and only emits/activates the 32 unlockable htids.
    let hb = client.call_rpc("tmHeroBook.getInfo", vec![], false);
    assert_eq!(hb.err, "ok");
    assert!(
        hb.ret.get_field("1").is_none(),
        "protagonist 1 must not appear in tmHeroBook.getInfo: {:?}",
        hb.ret
    );
    assert_eq!(
        client
            .call_rpc("tmHeroBook.activate", vec![Value::Int(1)], false)
            .err,
        "invalid_htid"
    );
    assert_eq!(
        client
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/hero 101".into())],
                false,
            )
            .err,
        "ok"
    );
    let hb_with_101 = client.call_rpc("tmHeroBook.getInfo", vec![], false);
    assert_eq!(hb_with_101.err, "ok");
    assert_eq!(
        hb_with_101.ret.get_field("101").and_then(Value::as_i64),
        Some(1)
    );
    let hb_act = client.call_rpc("tmHeroBook.activate", vec![Value::Int(101)], false);
    assert_eq!(hb_act.err, "ok");
    assert_eq!(hb_act.ret.as_str(), Some("ok"));
    assert_eq!(
        client
            .call_rpc("heroBook.getInfo", vec![], false)
            .ret
            .get_field("101")
            .and_then(Value::as_i64),
        Some(2)
    );

    let gw = client.call_rpc("tmCrossGuildWar.getTaskInfo", vec![], false);
    assert_eq!(gw.err, "ok");
    assert_eq!(
        client.call_rpc("crossGuildWar.getTaskInfo", vec![], false).err,
        "ok"
    );

    let wc = client.call_rpc("tmWorldChampion.getInfo", vec![], false);
    assert_eq!(wc.err, "ok");
    assert_eq!(wc.ret.get_field("ret").and_then(Value::as_str), Some("data_empty"));
    assert_eq!(
        client
            .call_rpc("worldChampion.getInfo", vec![], false)
            .ret
            .get_field("ret")
            .and_then(Value::as_str),
        Some("data_empty")
    );

    let cd_tm = client.call_rpc("tmCopyDaily.getDailyCopyInfo", vec![], false);
    assert_eq!(cd_tm.err, "ok");

    // 2. dota.* / tmDota.* & timeMachineDotaTop.*
    let dota_info = client.call_rpc("tmDota.getInfo", vec![], false);
    assert_eq!(dota_info.err, "ok");
    assert!(dota_info.ret.get_field("normal_now_attack_num").is_some());
    assert!(dota_info.ret.get_field("elite_now_attack_num").is_some());

    assert_eq!(
        client
            .call_rpc("dota.attackNormalTower", vec![Value::Int(20)], false)
            .err,
        "ok"
    );
    // DotaProxy.lua sends { layer, battleInfo, isWin } (3 args)
    assert_eq!(
        client
            .call_rpc(
                "dota.resultNormalTower",
                vec![Value::Int(20), Value::empty_array(), Value::Bool(true)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.openBoxReward", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.attackEliteTower", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.passEliteTower", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.sweepEliteTower", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.buyNormalAttackNum", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.buyEliteAttackNum", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.resetNormalTower", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.sweepNormalTower", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.resetNormalTower", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.sweepNormalTowerQuick", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("dota.resetNormalTower", vec![], false)
            .err,
        "ok"
    );
    let onekey_dota = client.call_rpc("tmDota.oneKeySweepNormalTower", vec![], false);
    assert_eq!(onekey_dota.err, "ok");
    assert_eq!(
        onekey_dota.ret.get_field("layer").and_then(Value::as_i64),
        Some(21)
    );

    let top_info = client.call_rpc("timeMachineDotaTop.getInfo", vec![], false);
    assert_eq!(top_info.err, "ok");
    assert_eq!(
        top_info.ret.get_field("isRecDay").and_then(Value::as_i64),
        Some(0)
    );

    let layer_rank = client.call_rpc("timeMachineDotaTop.getLayerRank", vec![], false);
    assert_eq!(layer_rank.err, "ok");
    assert_eq!(
        layer_rank
            .ret
            .get_field("self")
            .and_then(|s| s.get_field("layer"))
            .and_then(Value::as_i64),
        Some(21)
    );
    let first_rank_row = layer_rank
        .ret
        .get_field("rank")
        .and_then(val_dense)
        .and_then(|a| a.first())
        .expect("at least 1 rank row");
    assert!(
        first_rank_row
            .get_field("server_id")
            .and_then(Value::as_i64)
            .is_some(),
        "server_id must be numeric for Lua modulo"
    );
    assert_ne!(
        first_rank_row.get_field("dress_id").and_then(Value::as_i64),
        Some(0),
        "dress_id must be omitted (nil) rather than 0"
    );

    let top_hist = client.call_rpc("timeMachineDotaTop.getRankHistory", vec![], false);
    assert_eq!(top_hist.err, "ok");
    assert_eq!(
        client
            .call_rpc("timeMachineDotaTop.recTodayReward", vec![], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc("timeMachineDotaTop.recTodayReward", vec![], false)
            .ret
            .as_str(),
        Some("received")
    );
    assert_eq!(
        client
            .call_rpc("timeMachineDotaTop.recRankReward", vec![Value::Int(0)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let top_form = client.call_rpc(
        "timeMachineDotaTop.getFormation",
        vec![Value::Int(2900161), Value::String(pid.clone())],
        false,
    );
    assert_eq!(top_form.err, "ok");
    assert!(top_form.ret.get_field("userInfo").is_some());
    assert!(top_form.ret.get_field("position").is_some());
    assert!(top_form.ret.get_field("allHeros").is_some());

    // 3. timeMachineArena.*
    let tma_info = client.call_rpc("timeMachineArena.getInfo", vec![], false);
    assert_eq!(tma_info.err, "ok");
    let top_entry = tma_info
        .ret
        .get_field("topInfo")
        .and_then(val_dense)
        .and_then(|a| a.first())
        .expect("topInfo[0]");
    assert!(top_entry.get_field("server_id").and_then(Value::as_i64).is_some());
    assert!(top_entry.get_field("dress_id").is_none());

    assert_eq!(
        client
            .call_rpc("timeMachineArena.match", vec![], false)
            .err,
        "ok"
    );
    let refreshed = client.call_rpc("timeMachineArena.refreshMatchPlayer", vec![], false);
    assert_eq!(refreshed.err, "ok");
    assert!(refreshed
        .ret
        .get_field("playerInfo")
        .and_then(val_dense)
        .is_some_and(|a| !a.is_empty()));

    let atk_match = client.call_rpc(
        "timeMachineArena.attackMatchPlayer",
        vec![Value::Int(2900161), Value::String("pid_1".into())],
        false,
    );
    assert_eq!(atk_match.err, "ok");
    assert_eq!(
        atk_match.ret.get_field("err").and_then(Value::as_str),
        Some("ok")
    );
    assert!(atk_match.ret.get_field("battleRecord").is_some());

    let clg_win = client.call_rpc(
        "timeMachineArena.challengeWinner",
        vec![Value::Int(2900161), Value::String("pid_1".into())],
        false,
    );
    assert_eq!(clg_win.err, "ok");
    assert_eq!(
        clg_win.ret.get_field("err").and_then(Value::as_str),
        Some("ok")
    );

    let def_rank = client.call_rpc("timeMachineArena.getDefendRank", vec![], false);
    assert_eq!(def_rank.err, "ok");
    assert!(def_rank.ret.get_field("self").is_some());
    assert!(def_rank.ret.get_field("rank").is_some());

    let tma_form = client.call_rpc(
        "timeMachineArena.getFormation",
        vec![Value::Int(2900161), Value::String("pid_1".into())],
        false,
    );
    assert_eq!(tma_form.err, "ok");
    assert!(tma_form.ret.get_field("userInfo").is_some());
    assert!(tma_form.ret.get_field("allHeros").is_some());

    assert_eq!(
        client
            .call_rpc("timeMachineArena.getRankHistory", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("timeMachineArena.recRankReward", vec![Value::Int(0)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc("timeMachineArena.leave", vec![], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // 4. timeMachineCopy.oneKeySweepCopy
    let tm_onekey = client.call_rpc("timeMachineCopy.oneKeySweepCopy", vec![], false);
    assert_eq!(tm_onekey.err, "ok");
    assert!(tm_onekey.ret.get_field("drop").is_some());
    assert!(tm_onekey.ret.get_field("reward").is_some());
    assert!(tm_onekey
        .ret
        .get_field("list")
        .and_then(|l| l.get_field("copyData"))
        .is_some());

    // 5. tmProgress.getInfo & tmProgress.receiveReward (MHT layer 21 => "3" == 10021 => ID 301 eligible!)
    let prog = client.call_rpc("tmProgress.getInfo", vec![], false);
    assert_eq!(prog.err, "ok");
    assert_eq!(
        prog.ret
            .get_field("data")
            .and_then(|d| d.get_field("3"))
            .and_then(Value::as_i64),
        Some(10021)
    );
    assert_eq!(
        client
            .call_rpc("tmProgress.receiveReward", vec![Value::Int(301)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc("tmProgress.receiveReward", vec![Value::Int(301)], false)
            .ret
            .as_str(),
        Some("received")
    );

    // 6. timeMachineTreasureBox.{getInfo, openBox, boxLevelUp}
    let tb_open_1arg = client.call_rpc("timeMachineTreasureBox.openBox", vec![Value::Int(1)], false);
    assert_eq!(tb_open_1arg.err, "ok");
    assert!(tb_open_1arg.ret.get_field("copper").is_some());
    assert!(tb_open_1arg.ret.get_field("item").is_some());

    // Open remaining 750 boxes to cross 4000 box exp and level up box 1
    let tb_open_batch = client.call_rpc(
        "timeMachineTreasureBox.openBox",
        vec![Value::Int(1), Value::Int(750)],
        false,
    );
    assert_eq!(tb_open_batch.err, "ok");
    assert_eq!(
        client
            .call_rpc("timeMachineTreasureBox.boxLevelUp", vec![Value::Int(1)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let tb_info = client.call_rpc("timeMachineTreasureBox.getInfo", vec![], false);
    assert_eq!(tb_info.err, "ok");
    let box1_lv = val_dense(&tb_info.ret)
        .and_then(|a| a.first())
        .and_then(|b| b.get_field("level"))
        .and_then(Value::as_i64);
    assert_eq!(box1_lv, Some(2));

    drop(client);
    server.shutdown();

    // 7. Cold WAL restart parity for M3 Iter3 engines
    let server2 = RunningServer::start(cfg).expect("cold restart iter3 server");
    let ticket2 = strict_auth_account(server2.http_addr, "m3_iter3_acc", "TamQuoc@2026");
    let mut client2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        client2
            .call_rpc("user.login", vec![ticket2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client2
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let cold_hb = client2.call_rpc("tmHeroBook.getInfo", vec![], false);
    assert!(cold_hb.ret.get_field("1").is_none());
    assert_eq!(
        cold_hb.ret.get_field("101").and_then(Value::as_i64),
        Some(2)
    );
    assert_eq!(
        client2
            .call_rpc("tmProgress.receiveReward", vec![Value::Int(301)], false)
            .ret
            .as_str(),
        Some("received")
    );
    let cold_tb = client2.call_rpc("timeMachineTreasureBox.getInfo", vec![], false);
    assert_eq!(
        val_dense(&cold_tb.ret)
            .and_then(|a| a.first())
            .and_then(|b| b.get_field("level"))
            .and_then(Value::as_i64),
        Some(2)
    );
    assert_eq!(
        client2
            .call_rpc("timeMachineDotaTop.getInfo", vec![], false)
            .ret
            .get_field("isRecDay")
            .and_then(Value::as_i64),
        Some(1)
    );
    assert_eq!(
        client2
            .call_rpc("timeMachineArena.getInfo", vec![], false)
            .ret
            .get_field("atkNum")
            .and_then(Value::as_i64),
        Some(1)
    );
    drop(client2);
    server2.shutdown();
}

#[test]
fn strict_m3_iter4_tm_and_main_fixes_e2e() {
    let tmp = TempDirGuard::new("m3_iter4_fixes_strict_all");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict_all server");
    let ticket = strict_auth_account(server.http_addr, "m3_iter4_acc", "TamQuoc@2026");
    let pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(server.tcp_addr);

    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter4TM".into())],
                false,
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    for cmd in ["/level 90", "/gold 100000", "/copper 500000"] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(cmd.into())],
                    false,
                )
                .err,
            "ok"
        );
    }
    for _ in 0..2 {
        assert_eq!(
            client
                .call_rpc("user.buyExecution", vec![Value::Int(20)], false)
                .err,
            "ok"
        );
    }

    // 1. copy.sweep limit honors copy.db:strongh.default_limit (`100101 -> 99`)
    assert_eq!(
        client
            .call_rpc("copy.getCopy", vec![Value::Int(1001)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.attack",
                vec![Value::Int(1001), Value::Int(100101)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100101), Value::empty_array()],
                false,
            )
            .err,
        "ok"
    );
    let sweep_98 = client.call_rpc(
        "copy.sweep",
        vec![Value::Int(1001), Value::Int(100101), Value::Int(98)],
        false,
    );
    assert_eq!(sweep_98.err, "ok");
    let sweep_100 = client.call_rpc(
        "copy.sweep",
        vec![Value::Int(1001), Value::Int(100101), Value::Int(1)],
        false,
    );
    assert_eq!(sweep_100.err, "attack_limit_reached");

    // 2. transferSex.* (500 gold in Main) & tmTransferSex.* (free in TM)
    let ts0 = client.call_rpc("transferSex.getInfo", vec![], false);
    assert_eq!(ts0.err, "ok");
    assert_eq!(ts0.ret.get_field("count").and_then(Value::as_i64), Some(0));

    let gold_before = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold_num")
        .and_then(Value::as_i64)
        .unwrap();
    let tr1 = client.call_rpc("transferSex.transSex", vec![], false);
    assert_eq!(tr1.err, "ok");
    assert_eq!(tr1.ret, Value::Bool(true));
    let user_after_tr1 = client.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(
        user_after_tr1.get_field("gold_num").and_then(Value::as_i64),
        Some(gold_before - 500)
    );
    assert_eq!(
        user_after_tr1.get_field("utid").and_then(Value::as_i64),
        Some(2)
    );

    let tm_ts1 = client.call_rpc("tmTransferSex.getInfo", vec![], false);
    assert_eq!(tm_ts1.err, "ok");
    assert_eq!(tm_ts1.ret.get_field("count").and_then(Value::as_i64), Some(1));
    assert!(
        tm_ts1
            .ret
            .get_field("buy_time")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
    );

    let tr2 = client.call_rpc("tmTransferSex.transSex", vec![], false);
    assert_eq!(tr2.err, "ok");
    assert_eq!(tr2.ret, Value::Bool(true));
    let user_after_tr2 = client.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(
        user_after_tr2.get_field("gold_num").and_then(Value::as_i64),
        Some(gold_before - 500),
        "tmTransferSex.transSex must be free in TM"
    );
    assert_eq!(
        user_after_tr2.get_field("utid").and_then(Value::as_i64),
        Some(1)
    );
    let tr3 = client.call_rpc("tmTransferSex.transSex", vec![], false);
    assert_ne!(tr3.err, "ok", "3rd transferSex must be rejected (max 2)");

    // 3. Formation DTOs (`position` 1-based `"1".."6"`, no `0`, full HeroFormationInfo fields)
    for method in [
        "timeMachineArena.getFormation",
        "timeMachineDotaTop.getFormation",
        "tmTop.getFormation",
        "top.getFullPlatFormation",
        "top.getWorldFormation",
    ] {
        let resp = client.call_rpc(
            method,
            vec![Value::Int(2900161), Value::String(pid.clone()), Value::Int(uid as i32)],
            false,
        );
        assert_eq!(resp.err, "ok", "{method} must succeed");
        let Some(Value::Object(pos)) = resp.ret.get_field("position") else {
            panic!("{method} missing position map");
        };
        assert!(pos.get("0").is_none(), "{method} must not emit slot 0");
        assert!(
            pos.get("1").and_then(Value::as_i64).unwrap_or(0) > 0,
            "{method} must have slot 1"
        );
        for k in ["1", "2", "3", "4", "5", "6"] {
            if let Some(val) = pos.get(k) {
                assert_ne!(val.as_i64(), Some(0), "{method} slot {k} must omit 0");
            }
        }
        assert!(resp.ret.get_field("soulStone").is_some(), "{method} missing soulStone");
        assert!(resp.ret.get_field("soulJade").is_some(), "{method} missing soulJade");
        assert!(resp.ret.get_field("topanimal").is_some(), "{method} missing topanimal");
    }

    // 4. tmTop.* & top.* rank endpoints with numeric server_id
    for (method, extra_key) in [
        ("tmTop.getWorldFightForceRank", "fight_force"),
        ("tmTop.getWorldCopyStarRank", "star_normal"),
        ("tmTop.getWorldDotaLayerRank", "normal_layer"),
        ("tmTop.getTMCrossGuildFightForceRank", "guild_fight_force"),
    ] {
        let r = client.call_rpc(method, vec![Value::Int(0), Value::Int(50)], false);
        assert_eq!(r.err, "ok", "{method} must succeed");
        let self_entry = r
            .ret
            .get_field("self")
            .unwrap_or_else(|| panic!("{method} missing self"));
        assert!(
            self_entry
                .get_field("server_id")
                .and_then(Value::as_i64)
                .is_some(),
            "{method} self.server_id must be numeric"
        );
        assert!(
            self_entry.get_field(extra_key).is_some(),
            "{method} self missing {extra_key}"
        );
        let rank_val = r
            .ret
            .get_field("rank")
            .unwrap_or_else(|| panic!("{method} missing rank"));
        let rows: Vec<&Value> = match rank_val {
            Value::Array { dense, assoc } => {
                dense.iter().chain(assoc.iter().map(|(_, v)| v)).collect()
            }
            Value::Object(obj) => obj.iter().map(|(_, v)| v).collect(),
            other => panic!("{method} unexpected rank value: {other:?}"),
        };
        assert!(!rows.is_empty(), "{method} rank must be non-empty");
        for row in rows {
            assert!(
                row.get_field("server_id").and_then(Value::as_i64).is_some(),
                "{method} rank row server_id must be numeric"
            );
        }
    }

    let pres = client.call_rpc("tmTop.getCrossGuildPresidentInfo", vec![], false);
    assert_eq!(pres.err, "ok");
    assert!(pres
        .ret
        .get_field("server_id")
        .and_then(Value::as_i64)
        .is_some());
    assert!(pres.ret.get_field("fight_force_max").is_some());

    let uinfo = client.call_rpc(
        "top.getUserInfo",
        vec![Value::Int(2900161), Value::String(pid.clone()), Value::Int(uid as i32)],
        false,
    );
    assert_eq!(uinfo.err, "ok");
    assert!(uinfo
        .ret
        .get_field("server_id")
        .and_then(Value::as_i64)
        .is_some());

    // 5. tmCrossGuildWar.* SuperMap dual-socket flow
    let host = client.call_rpc("tmCrossGuildWar.getHostInfo", vec![], false);
    assert_eq!(host.err, "ok");
    assert!(host.ret.get_field("ip").and_then(Value::as_str).is_some());
    assert!(host.ret.get_field("port").and_then(Value::as_i64).is_some());

    let mut sm_client = StrictWireClient::connect(server.tcp_addr);
    let sm_login = sm_client.call_rpc(
        "tmCrossGuildWar.login",
        vec![
            Value::String("game2900161".into()),
            Value::String(pid.clone()),
            Value::Int(uid as i32),
        ],
        false,
    );
    assert_eq!(sm_login.err, "ok");

    let sm_enter = sm_client.call_rpc("tmCrossGuildWar.userEnter", vec![], true);
    assert_eq!(sm_enter.err, "ok");
    let pushes = sm_client.drain_pushes();
    assert!(
        pushes
            .iter()
            .any(|p| p.callback_name.as_deref() == Some("tmGuildWar.PushUserMapAllData")),
        "expected tmGuildWar.PushUserMapAllData push on tmCrossGuildWar.userEnter, got: {:?}",
        pushes.iter().map(|p| &p.callback_name).collect::<Vec<_>>()
    );

    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.justPlay", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.preMarch", vec![Value::Int(100601)], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.march", vec![Value::Int(100601)], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.marchSpeedUp", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc(
                "tmCrossGuildWar.challenge",
                vec![Value::Int(uid as i32)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.reborn", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.revive", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.getGuildRankList", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.getPersonalRankList", vec![], false)
            .err,
        "ok"
    );
    let b_logs = sm_client.call_rpc("tmCrossGuildWar.getGuildBattleLog", vec![], false);
    assert_eq!(b_logs.err, "ok");
    assert!(!b_logs
        .ret
        .get_field("ret")
        .and_then(|r| r.get_field("UserBattleLogList"))
        .and_then(val_dense)
        .unwrap_or(&[])
        .is_empty());
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.getProceedInfo", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.receivePorceed", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.getPromoted", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.getJointMemberList", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.register", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.receiveGuildGift", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.tryBuyGuildGift", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        sm_client
            .call_rpc("tmCrossGuildWar.userLeave", vec![], false)
            .err,
        "ok"
    );
    drop(sm_client);
    drop(client);
    server.shutdown();

    // 6. Cold WAL restart verifies transferSex & SuperMap state persistence
    let server2 = RunningServer::start(cfg).expect("cold restart iter4 server");
    let ticket2 = strict_auth_account(server2.http_addr, "m3_iter4_acc", "TamQuoc@2026");
    let mut client2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        client2
            .call_rpc("user.login", vec![ticket2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client2
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let ts_cold = client2.call_rpc("transferSex.getInfo", vec![], false);
    assert_eq!(ts_cold.ret.get_field("count").and_then(Value::as_i64), Some(2));
    assert!(
        ts_cold
            .ret
            .get_field("buy_time")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
    );
    let cold_logs = client2.call_rpc("tmCrossGuildWar.getGuildBattleLog", vec![], false);
    assert_eq!(cold_logs.err, "ok");
    assert!(!cold_logs
        .ret
        .get_field("ret")
        .and_then(|r| r.get_field("UserBattleLogList"))
        .and_then(val_dense)
        .unwrap_or(&[])
        .is_empty());

    drop(client2);
    server2.shutdown();
}

#[test]
fn e2e_m3_iter5_cross_guild_and_copy_isolation() {
    let tmp = TempDirGuard::new("m3_iter5_cross_guild_copy");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start iter5 server");

    let ticket = strict_auth_account(server.http_addr, "m3_iter5_acc", "TamQuoc@2026");
    let pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter5Hero".into())],
                false,
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    for cmd in ["/level 120", "/gold 100000", "/copper 600000000"] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(cmd.into())],
                    false,
                )
                .err,
            "ok"
        );
    }
    for _ in 0..10 {
        assert_eq!(
            client
                .call_rpc("user.buyExecution", vec![Value::Int(20)], false)
                .err,
            "ok"
        );
    }

    // 1. CopyCampaignEngine Main-vs-TM bleed isolation:
    // Clear & sweep Main `copy` 100101 99/99 -> TM `timeMachineCopy` MUST remain 0/99 & `tmTop` 0 stars!
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100101), Value::empty_array()],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.sweep",
                vec![Value::Int(1001), Value::Int(100101), Value::Int(98)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.sweep",
                vec![Value::Int(1001), Value::Int(100101), Value::Int(1)],
                false,
            )
            .err,
        "attack_limit_reached"
    );

    let tm_chap = client.call_rpc("timeMachineCopy.getCopy", vec![Value::Int(1001)], false);
    assert_eq!(tm_chap.err, "ok");
    assert_eq!(tm_chap.ret.get_field("score").and_then(Value::as_i64), Some(0));
    let tm_rank_before = client.call_rpc(
        "tmTop.getWorldCopyStarRank",
        vec![Value::Int(0), Value::Int(10)],
        false,
    );
    assert_eq!(tm_rank_before.err, "ok");
    assert_eq!(
        tm_rank_before
            .ret
            .get_field("self")
            .and_then(|s| s.get_field("star_normal"))
            .and_then(Value::as_i64),
        Some(0)
    );

    // Attack & pass TM `timeMachineCopy` 100101 -> succeeds independently!
    assert_eq!(
        client
            .call_rpc(
                "timeMachineCopy.attack",
                vec![Value::Int(1001), Value::Int(100101)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "timeMachineCopy.pass",
                vec![Value::Int(1001), Value::Int(100101), Value::empty_array()],
                false,
            )
            .err,
        "ok"
    );
    let tm_rank_after = client.call_rpc(
        "tmTop.getWorldCopyStarRank",
        vec![Value::Int(0), Value::Int(10)],
        false,
    );
    assert_eq!(
        tm_rank_after
            .ret
            .get_field("self")
            .and_then(|s| s.get_field("star_normal"))
            .and_then(Value::as_i64),
        Some(3)
    );

    // 2. [tm]CrossGuild.* + LegionCrossServerScene entry RPCs under --strict-all:
    let glist = client.call_rpc(
        "tmCrossGuild.getGuildList",
        vec![Value::Int(0), Value::Int(10)],
        false,
    );
    assert_eq!(glist.err, "ok");
    assert!(glist.ret.get_field("count").and_then(Value::as_i64).unwrap_or(0) >= 1);

    let search = client.call_rpc(
        "tmCrossGuild.getGuildListByName",
        vec![Value::Int(0), Value::Int(10), Value::String("VôSong".into())],
        false,
    );
    assert_eq!(search.err, "ok");
    assert_eq!(search.ret.get_field("count").and_then(Value::as_i64), Some(1));

    let apply = client.call_rpc("tmCrossGuild.applyGuild", vec![Value::Int(10001)], false);
    assert_eq!(apply.err, "ok");
    assert_eq!(apply.ret.as_str(), Some("ok"));
    let cancel = client.call_rpc("tmCrossGuild.cancelApply", vec![Value::Int(10001)], false);
    assert_eq!(cancel.err, "ok");

    // Not in guild yet -> getGuildInfo returns "not_In_Guild"
    assert_eq!(
        client
            .call_rpc("tmCrossGuild.getGuildInfo", vec![], false)
            .ret
            .as_str(),
        Some("not_In_Guild")
    );

    // Create cross-server guild
    let created = client.call_rpc(
        "tmCrossGuild.createGuild",
        vec![Value::String("LongHổ".into())],
        false,
    );
    assert_eq!(created.err, "ok");
    assert_eq!(
        created.ret.get_field("ret").and_then(Value::as_str),
        Some("ok")
    );
    let created_gid = created
        .ret
        .get_field("info")
        .and_then(|i| i.get_field("guild_id"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    assert!(created_gid >= 10_002);

    // Essential scene-entry RPCs (`LegionCrossServerProxy:essentialData`)
    let ginfo = client.call_rpc("tmCrossGuild.getGuildInfo", vec![], false);
    assert_eq!(ginfo.err, "ok");
    assert_eq!(
        ginfo.ret.get_field("guild_name").and_then(Value::as_str),
        Some("LongHổ")
    );
    let minfo = client.call_rpc(
        "tmCrossGuild.getMemberInfo",
        vec![Value::Int(2900161), Value::String(pid.clone())],
        false,
    );
    assert_eq!(minfo.err, "ok");
    assert_eq!(
        minfo.ret.get_field("guild_id").and_then(Value::as_i64),
        Some(created_gid)
    );
    assert_eq!(
        client
            .call_rpc(
                "tmCrossGuild.getGuildApplyList",
                vec![Value::Int(0), Value::Int(10)],
                false,
            )
            .err,
        "ok"
    );
    let rename_act = client.call_rpc("tmCrossGuildNameActivity.getInfo", vec![], false);
    assert_eq!(rename_act.err, "ok");
    assert!(rename_act.ret.get_field("createTime").is_some());
    assert_eq!(
        client
            .call_rpc("tmCrossGuildTech.getInfo", vec![], false)
            .err,
        "ok"
    );
    let cgcb = client.call_rpc("tmCGCBBoss.getBaseInfo", vec![], false);
    assert_eq!(cgcb.err, "ok");
    assert_eq!(cgcb.ret.as_str(), Some("close"));

    // Scene/Member/Setting actions
    assert_eq!(
        client
            .call_rpc(
                "tmCrossGuild.getMemberList",
                vec![Value::Int(0), Value::Int(25)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("tmCrossGuild.getDynamicList", vec![], false)
            .err,
        "ok"
    );
    assert_eq!(
        client.call_rpc("tmCrossGuild.sign", vec![], false).ret.as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc("tmCrossGuild.modifyPost", vec![Value::String("Chào mừng".into())], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc(
                "tmCrossGuild.modifySlogan",
                vec![Value::String("Chiến thắng".into())],
                false,
            )
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc("tmCrossGuild.modifyQQ", vec![Value::String("888999".into())], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc("tmCrossGuild.modifyIcon", vec![Value::Int(3)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client
            .call_rpc("tmCrossGuild.contribute", vec![Value::Int(1)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // tmTop & tmCrossGuildWar pick up created cross_guild_id & guild_name
    let tm_cg_rank = client.call_rpc(
        "tmTop.getTMCrossGuildFightForceRank",
        vec![Value::Int(0), Value::Int(20)],
        false,
    );
    assert_eq!(tm_cg_rank.err, "ok");
    assert_eq!(
        tm_cg_rank
            .ret
            .get_field("self")
            .and_then(|s| s.get_field("cross_guild_id"))
            .and_then(Value::as_i64),
        Some(created_gid)
    );
    assert_eq!(
        tm_cg_rank
            .ret
            .get_field("self")
            .and_then(|s| s.get_field("guild_name"))
            .and_then(Value::as_str),
        Some("LongHổ")
    );

    drop(client);
    server.shutdown();

    // 3. Cold WAL restart verifies both isolated TM copy progress and CrossGuild state
    let server2 = RunningServer::start(cfg).expect("cold restart iter5 server");
    let ticket2 = strict_auth_account(server2.http_addr, "m3_iter5_acc", "TamQuoc@2026");
    let mut client2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        client2
            .call_rpc("user.login", vec![ticket2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client2
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    let cold_user = client2.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(
        cold_user.get_field("cross_guild_id").and_then(Value::as_i64),
        Some(created_gid)
    );
    let cold_ginfo = client2.call_rpc("tmCrossGuild.getGuildInfo", vec![], false);
    assert_eq!(cold_ginfo.err, "ok");
    assert_eq!(
        cold_ginfo.ret.get_field("guild_name").and_then(Value::as_str),
        Some("LongHổ")
    );
    assert_eq!(
        cold_ginfo.ret.get_field("qq").and_then(Value::as_str),
        Some("888999")
    );
    let cold_tm_rank = client2.call_rpc(
        "tmTop.getWorldCopyStarRank",
        vec![Value::Int(0), Value::Int(10)],
        false,
    );
    assert_eq!(
        cold_tm_rank
            .ret
            .get_field("self")
            .and_then(|s| s.get_field("star_normal"))
            .and_then(Value::as_i64),
        Some(3)
    );
    let cold_main_chap = client2.call_rpc("copy.getCopy", vec![Value::Int(1001)], false);
    assert_eq!(
        cold_main_chap
            .ret
            .get_field("va_copy_info")
            .and_then(|v| v.get_field("100101"))
            .and_then(|s| s.get_field("pass"))
            .and_then(Value::as_i64),
        Some(99)
    );
    let cold_tm_chap = client2.call_rpc("timeMachineCopy.getCopy", vec![Value::Int(1001)], false);
    assert_eq!(
        cold_tm_chap
            .ret
            .get_field("va_copy_info")
            .and_then(|v| v.get_field("100101"))
            .and_then(|s| s.get_field("pass"))
            .and_then(Value::as_i64),
        Some(1)
    );

    // Dismiss guild cleanly
    assert_eq!(
        client2
            .call_rpc("tmCrossGuild.quitGuild", vec![], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client2
            .call_rpc("tmCrossGuild.getGuildInfo", vec![], false)
            .ret
            .as_str(),
        Some("not_In_Guild")
    );

    drop(client2);
    server2.shutdown();
}

fn strict_login_or_create_on_server(
    http_addr: std::net::SocketAddr,
    tcp_addr: std::net::SocketAddr,
    acct_name: &str,
    server_id_str: &str,
    char_name: &str,
) -> (StrictWireClient, u64, String) {
    let group_id = server_id_str.strip_prefix("game").unwrap_or(server_id_str);
    let ticket = strict_auth_account_for_group(http_addr, acct_name, "TamQuoc@2026", group_id);
    let pid = ticket.pid.clone();
    let mut client = StrictWireClient::connect(tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    let before = client.call_rpc("user.getUserBeforLogin", vec![], false);
    assert_eq!(before.err, "ok");
    if before.ret.get_field("uid").and_then(Value::as_i64).is_none() {
        assert_eq!(
            client
                .call_rpc(
                    "user.createUser",
                    vec![Value::Int(1), Value::String(char_name.into())],
                    false,
                )
                .ret
                .as_str(),
            Some("ok")
        );
    }
    let ubl = client.call_rpc("user.getUserBeforLogin", vec![], false);
    let uid = ubl
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .expect("uid present") as u64;
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    (client, uid, pid)
}

#[test]
fn strict_e2e_iter6_ranklist_formation_s162_and_cross_guild_wal() {
    let dir = TempDirGuard::new("iter6_all");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start iter6 server");

    // 1. S162 ("game2900162") server_id parity across tmUser.getUser, tmCrossGuild.getMemberInfo & tmTop.getFormation
    let (mut boss, boss_uid, boss_pid) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "iter6_boss_b",
        "game2900162",
        "BossB",
    );
    let boss_user = boss.call_rpc("tmUser.getUser", vec![], false);
    assert_eq!(boss_user.err, "ok");
    assert_eq!(
        boss_user.ret.get_field("group_id").and_then(Value::as_str),
        Some("2900162")
    );
    assert_eq!(
        boss_user.ret.get_field("server_id").and_then(Value::as_i64),
        Some(2_900_162)
    );

    // Give copper & create guild on S162
    assert_eq!(
        boss.call_rpc(
            "chat.sendWorld",
            vec![Value::String("/silver 600000000".into())],
            false,
        )
        .err,
        "ok"
    );
    let cr_b = boss.call_rpc(
        "tmCrossGuild.createGuild",
        vec![Value::String("TestB".into())],
        false,
    );
    assert_eq!(cr_b.ret.get_field("ret").and_then(Value::as_str), Some("ok"));
    let gid_b = cr_b
        .ret
        .get_field("info")
        .and_then(|i| i.get_field("guild_id"))
        .and_then(Value::as_i64)
        .unwrap();

    let minfo = boss.call_rpc(
        "tmCrossGuild.getMemberInfo",
        vec![Value::Int(2_900_162), Value::String(boss_pid.clone())],
        false,
    );
    assert_eq!(minfo.err, "ok");
    assert_eq!(
        minfo.ret.get_field("server_id").and_then(Value::as_i64),
        Some(2_900_162),
        "tmCrossGuild.getMemberInfo.server_id must match tmUser.getUser.server_id on S162"
    );

    // 2. tmTop.getGuildPresidentInfo nested map `{ [uid] = { ... } }` & NPC guild 10001
    let pres_npc = boss.call_rpc(
        "tmTop.getGuildPresidentInfo",
        vec![Value::Int(10_001)],
        false,
    );
    assert_eq!(pres_npc.err, "ok");
    let Value::Object(ref npc_outer) = pres_npc.ret else {
        panic!("tmTop.getGuildPresidentInfo must return nested map, got {:?}", pres_npc.ret);
    };
    let npc_entries: Vec<(&str, &Value)> = npc_outer.iter().collect();
    assert_eq!(npc_entries.len(), 1);
    let npc_leader = npc_entries[0].1;
    assert_eq!(npc_leader.get_field("uname").and_then(Value::as_str), Some("Tào Tháo"));
    assert!(npc_leader.get_field("fight_force_max").is_some());
    assert!(npc_leader.get_field("htid").is_some());

    let pres_b = boss.call_rpc(
        "tmTop.getGuildPresidentInfo",
        vec![Value::Int(gid_b as i32)],
        false,
    );
    assert_eq!(pres_b.err, "ok");
    let Value::Object(ref b_outer) = pres_b.ret else {
        panic!("tmTop.getGuildPresidentInfo must return nested map");
    };
    let b_leader = b_outer
        .get(&boss_uid.to_string())
        .expect("outer key must be leader uid");
    assert_eq!(b_leader.get_field("uname").and_then(Value::as_str), Some("BossB"));
    assert_eq!(b_leader.get_field("server_id").and_then(Value::as_i64), Some(2_900_162));

    // 3. tmTop.getFormation heroAttr PropertyKey names (no numeric "1","4","5","9")
    let form = boss.call_rpc(
        "tmTop.getFormation",
        vec![
            Value::Int(2_900_162),
            Value::String(boss_pid.clone()),
            Value::Int(boss_uid as i32),
        ],
        false,
    );
    assert_eq!(form.err, "ok");
    let Value::Object(ref all_heros) = form.ret.get_field("allHeros").expect("allHeros") else {
        panic!("allHeros must be Object");
    };
    let hero_entries: Vec<(&str, &Value)> = all_heros.iter().collect();
    assert!(!hero_entries.is_empty());
    for (_, h) in hero_entries {
        let attr = h.get_field("heroAttr").expect("heroAttr");
        assert!(attr.get_field("hpBase").and_then(Value::as_i64).is_some());
        assert!(attr.get_field("meleeDefBase").and_then(Value::as_i64).is_some());
        assert!(attr.get_field("magicDefBase").and_then(Value::as_i64).is_some());
        assert!(attr.get_field("generalAtkBase").and_then(Value::as_i64).is_some());
        for legacy in ["1", "4", "5", "9"] {
            assert!(attr.get_field(legacy).is_none(), "heroAttr must not emit numeric key {legacy}");
        }
    }

    // 4a. Offline dismiss with 2 members across cold WAL restart
    let (mut mem_b, _mem_b_uid, _) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "iter6_mem_b",
        "game2900162",
        "MemB",
    );
    assert_eq!(
        mem_b
            .call_rpc("tmCrossGuild.applyGuild", vec![Value::Int(gid_b as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let qid_b = boss
        .call_rpc(
            "tmCrossGuild.getGuildApplyList",
            vec![Value::Int(0), Value::Int(10)],
            false,
        )
        .ret
        .get_field("data")
        .and_then(|d| match d {
            Value::Object(m) => m.iter().next().and_then(|(k, _)| k.parse::<i64>().ok()),
            _ => None,
        })
        .expect("qid_b");
    assert_eq!(
        boss.call_rpc("tmCrossGuild.agreeApply", vec![Value::Int(qid_b as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    // MemB disconnects BEFORE BossB calls dismiss
    drop(mem_b);
    assert_eq!(
        boss.call_rpc("tmCrossGuild.dismiss", vec![], false)
            .ret
            .as_str(),
        Some("ok")
    );
    drop(boss);

    // 4b, 4c, 4d: Create guild with BossM, accept MemM, modify metadata + tech + dynamics, and leave AppP pending
    let (mut boss_m, _boss_m_uid, _) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "iter6_boss_m",
        "game2900161",
        "BossM",
    );
    assert_eq!(
        boss_m
            .call_rpc(
                "chat.sendWorld",
                vec![Value::String("/silver 600000000".into())],
                false,
            )
            .err,
        "ok"
    );
    let cr_m = boss_m.call_rpc(
        "tmCrossGuild.createGuild",
        vec![Value::String("OrigM".into())],
        false,
    );
    let gid_m = cr_m
        .ret
        .get_field("info")
        .and_then(|i| i.get_field("guild_id"))
        .and_then(Value::as_i64)
        .unwrap();

    let (mut mem_m, _mem_m_uid, mem_m_pid) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "iter6_mem_m",
        "game2900161",
        "MemM",
    );
    assert_eq!(
        mem_m
            .call_rpc("tmCrossGuild.applyGuild", vec![Value::Int(gid_m as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let qid_m = boss_m
        .call_rpc(
            "tmCrossGuild.getGuildApplyList",
            vec![Value::Int(0), Value::Int(10)],
            false,
        )
        .ret
        .get_field("data")
        .and_then(|d| match d {
            Value::Object(m) => m.iter().next().and_then(|(k, _)| k.parse::<i64>().ok()),
            _ => None,
        })
        .expect("qid_m");
    assert_eq!(
        boss_m
            .call_rpc("tmCrossGuild.agreeApply", vec![Value::Int(qid_m as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    drop(mem_m);

    assert_eq!(
        boss_m
            .call_rpc("tmCrossGuild.modifyPost", vec![Value::String("PostM".into())], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc("tmCrossGuild.modifySlogan", vec![Value::String("SlogM".into())], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc("tmCrossGuild.modifyIcon", vec![Value::Int(4)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc("tmCrossGuild.modifyQQ", vec![Value::String("998877".into())], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc(
                "tmCrossGuild.modifyPassWd",
                vec![Value::String("000000".into()), Value::String("123456".into())],
                false,
            )
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc(
                "tmCrossGuild.modifyName",
                vec![Value::String("NewM".into()), Value::String("123456".into())],
                false,
            )
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc(
                "tmCrossGuild.setMemberType",
                vec![
                    Value::Int(2_900_161),
                    Value::String(mem_m_pid.clone()),
                    Value::Int(2),
                ],
                false,
            )
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc(
                "tmCrossGuild.transPresident",
                vec![Value::Int(2_900_161), Value::String(mem_m_pid.clone())],
                false,
            )
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m.call_rpc("tmCrossGuild.sign", vec![], false).ret.as_str(),
        Some("ok")
    );
    assert_eq!(
        boss_m
            .call_rpc("tmCrossGuildTech.levelUp", vec![Value::Int(1)], false)
            .ret
            .get_field("level")
            .and_then(Value::as_i64),
        Some(1)
    );
    assert_eq!(
        boss_m
            .call_rpc("tmCrossGuildTech.levelUp", vec![Value::Int(1)], false)
            .ret
            .get_field("level")
            .and_then(Value::as_i64),
        Some(2)
    );

    // Pending applicant AppP
    let (mut app_p, _, _) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "iter6_app_p",
        "game2900161",
        "AppP",
    );
    assert_eq!(
        app_p
            .call_rpc("tmCrossGuild.applyGuild", vec![Value::Int(gid_m as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    drop(app_p);
    drop(boss_m);
    server.shutdown();

    // Cold WAL restart on the SAME data_dir!
    let server2 = RunningServer::start(cfg).expect("cold restart iter6 server");

    // Verify 4a: MemB is NOT in dismissed TestB guild
    let (mut mem_b2, _, _) = strict_login_or_create_on_server(
        server2.http_addr,
        server2.tcp_addr,
        "iter6_mem_b",
        "game2900162",
        "MemB",
    );
    let mem_b_user = mem_b2.call_rpc("tmUser.getUser", vec![], false);
    assert_eq!(
        mem_b_user.ret.get_field("cross_guild_id").and_then(Value::as_i64),
        Some(0),
        "offline dismiss must clear cross_guild_id on cold WAL restart"
    );
    assert_eq!(
        mem_b_user.ret.get_field("server_id").and_then(Value::as_i64),
        Some(2_900_162)
    );
    assert_eq!(
        mem_b2.call_rpc("tmCrossGuild.getGuildInfo", vec![], false).ret.as_str(),
        Some("not_In_Guild"),
        "dismissed guild must NOT resurrect for offline member"
    );
    assert_eq!(
        mem_b2
            .call_rpc("tmCrossGuild.applyGuild", vec![Value::Int(10_001)], false)
            .ret
            .as_str(),
        Some("joincd")
    );
    drop(mem_b2);

    // Verify 4b & 4c & 4d: MemM (new president), dynamics, tech_levels, and pending AppP
    let (mut mem_m2, _, _) = strict_login_or_create_on_server(
        server2.http_addr,
        server2.tcp_addr,
        "iter6_mem_m",
        "game2900161",
        "MemM",
    );
    let ginfo_m = mem_m2.call_rpc("tmCrossGuild.getGuildInfo", vec![], false);
    assert_eq!(ginfo_m.ret.get_field("guild_name").and_then(Value::as_str), Some("NewM"));
    assert_eq!(ginfo_m.ret.get_field("post").and_then(Value::as_str), Some("PostM"));
    assert_eq!(ginfo_m.ret.get_field("slogan").and_then(Value::as_str), Some("SlogM"));
    assert_eq!(ginfo_m.ret.get_field("guild_icon").and_then(Value::as_i64), Some(4));
    assert_eq!(ginfo_m.ret.get_field("qq").and_then(Value::as_str), Some("998877"));
    assert_eq!(ginfo_m.ret.get_field("leader_name").and_then(Value::as_str), Some("MemM"));
    assert_eq!(ginfo_m.ret.get_field("member_num").and_then(Value::as_i64), Some(2));

    let dyns = mem_m2.call_rpc("tmCrossGuild.getDynamicList", vec![], false);
    let Value::Array { dense, .. } = dyns.ret else {
        panic!("getDynamicList must return array");
    };
    assert!(dense.len() >= 5, "dynamics must survive cold WAL restart, got {}", dense.len());

    let tech = mem_m2.call_rpc("tmCrossGuildTech.getInfo", vec![], false);
    assert_eq!(
        tech.ret
            .get_field("1")
            .and_then(|t| t.get_field("level"))
            .and_then(Value::as_i64),
        Some(2),
        "tech_levels must survive cold WAL restart"
    );

    let applies = mem_m2.call_rpc(
        "tmCrossGuild.getGuildApplyList",
        vec![Value::Int(0), Value::Int(10)],
        false,
    );
    assert_eq!(
        applies.ret.get_field("count").and_then(Value::as_i64),
        Some(1),
        "pending guild.applies must survive cold WAL restart"
    );
    let pending_qid = applies
        .ret
        .get_field("data")
        .and_then(|d| match d {
            Value::Object(m) => m.iter().next().and_then(|(k, _)| k.parse::<i64>().ok()),
            _ => None,
        })
        .expect("pending qid");

    // Verify AppP sees isApplied=true, and leader MemM can accept AppP after restart
    let (mut app_p2, _, _) = strict_login_or_create_on_server(
        server2.http_addr,
        server2.tcp_addr,
        "iter6_app_p",
        "game2900161",
        "AppP",
    );
    let glist_p = app_p2.call_rpc(
        "tmCrossGuild.getGuildList",
        vec![Value::Int(0), Value::Int(10)],
        false,
    );
    let Value::Array { dense: g_rows, .. } = glist_p.ret.get_field("data").expect("data") else {
        panic!("guild list data array");
    };
    let applied_row = g_rows
        .iter()
        .find(|r| r.get_field("guild_id").and_then(Value::as_i64) == Some(gid_m))
        .expect("NewM present");
    assert_eq!(
        applied_row.get_field("isApplied"),
        Some(&Value::Bool(true))
    );

    assert_eq!(
        mem_m2
            .call_rpc("tmCrossGuild.agreeApply", vec![Value::Int(pending_qid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let ginfo_m2 = mem_m2.call_rpc("tmCrossGuild.getGuildInfo", vec![], false);
    assert_eq!(ginfo_m2.ret.get_field("member_num").and_then(Value::as_i64), Some(3));

    drop(app_p2);
    drop(mem_m2);
    server2.shutdown();
}

#[test]
fn strict_e2e_iter9_tm_reconnect_mixed_pure_and_ping_liveness() {
    let dir = TempDirGuard::new("iter9_tm_reconnect");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start iter9 TM reconnect server");

    // 0. Unauthenticated pre-auth guards for tmUser.* Stage A & Stage B methods
    {
        let mut unauth = StrictWireClient::connect(server.tcp_addr);
        let pre_ubl = unauth.call_rpc("tmUser.getUserBeforLogin", vec![], false);
        assert_eq!(pre_ubl.err, "not_authenticated");
        let pre_ulog = unauth.call_rpc("tmUser.userLogin", vec![Value::Int(1)], false);
        assert_eq!(pre_ulog.err, "not_authenticated");
        let pre_get = unauth.call_rpc("tmUser.getUser", vec![], false);
        assert_eq!(pre_get.err, "user_not_logged_in");
        let pre_enter = unauth.call_rpc("tmUser.enter", vec![], false);
        assert_eq!(pre_enter.err, "user_not_logged_in");
    }

    // 1. Socket A: create character, enter TM mode via `tmUser.enter`, then disconnect
    let (mut client_a, uid, pid) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "iter9_tm_reconn_user",
        "game2900161",
        "TmReconnHero",
    );
    let tm_enter_a = client_a.call_rpc("tmUser.enter", vec![], false);
    assert_eq!(tm_enter_a.err, "ok");
    assert_eq!(
        tm_enter_a.ret.get_field("ret").and_then(Value::as_str),
        Some("ok")
    );
    assert_eq!(
        tm_enter_a.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );
    drop(client_a);

    // Keep an online peer observer to verify Socket B re-binds its peer stream on `tmUser.userLogin`
    let (mut peer_obs, _, _) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "iter9_tm_reconn_peer",
        "game2900161",
        "TmPeerObs",
    );

    // 2. Socket B: Mixed TM reconnect handshake (`user.login` -> `tmUser.getUserBeforLogin` -> `tmUser.userLogin`)
    let ticket_b = strict_auth_account(server.http_addr, "iter9_tm_reconn_user", "TamQuoc@2026");
    assert_eq!(ticket_b.pid, pid);
    let mut client_b = StrictWireClient::connect(server.tcp_addr);
    let login_b = client_b.call_rpc("user.login", vec![ticket_b.login_map()], false);
    assert_eq!(login_b.err, "ok");
    assert_eq!(login_b.ret.as_str(), Some("ok"));

    let ubl_b = client_b.call_rpc("tmUser.getUserBeforLogin", vec![], false);
    assert_eq!(ubl_b.err, "ok");
    assert_eq!(
        ubl_b.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );

    let ulogin_b = client_b.call_rpc("tmUser.userLogin", vec![Value::Int(uid as i32)], false);
    assert_eq!(ulogin_b.err, "ok");
    assert_eq!(ulogin_b.ret.as_str(), Some("ok"));

    // Verify `world.bind_peer_stream` was triggered for Socket B on `tmUser.userLogin`
    assert_eq!(
        peer_obs
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("iter9_peer_bind_ping".into())],
                false,
            )
            .err,
        "ok"
    );
    let peer_pushes_b = client_b.drain_pushes();
    assert!(
        peer_pushes_b
            .iter()
            .any(|p| p.callback_name.as_deref() == Some("re.chat.getMsg")),
        "Socket B must receive peer push after tmUser.userLogin binds peer stream, got {:?}",
        peer_pushes_b
            .iter()
            .map(|p| p.callback_name.as_deref())
            .collect::<Vec<_>>()
    );

    // Verify `tmUser.enter` is safe & idempotent immediately after TM reconnect
    for _ in 0..2 {
        let ent = client_b.call_rpc("tmUser.enter", vec![], false);
        assert_eq!(ent.err, "ok");
        assert_eq!(ent.ret.get_field("ret").and_then(Value::as_str), Some("ok"));
        assert_eq!(
            ent.ret.get_field("uid").and_then(Value::as_i64),
            Some(uid as i64)
        );
    }

    let get_user_b = client_b.call_rpc("tmUser.getUser", vec![], false);
    assert_eq!(get_user_b.err, "ok");
    assert_eq!(
        get_user_b.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );
    assert_eq!(
        client_b
            .call_rpc("timeMachineCopy.getCopy", vec![Value::Int(1001)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_b.call_rpc("tmCopyDaily.getInfo", vec![], false).err,
        "ok"
    );

    // Verify TM push behavior (`tmUser.updateUser` delivered AFTER main response)
    let (bc_envs, bc_midx, bc_main) = client_b.call_rpc_with_raw_ordered(
        "tmUser.buyCopper",
        vec![Value::Int(1)],
        None,
        Some("tmUser.updateUser"),
    );
    assert_eq!(bc_main.err, "ok");
    let tm_push_idx = bc_envs
        .iter()
        .position(|e| e.callback_name.as_deref() == Some("tmUser.updateUser"))
        .expect("tmUser.updateUser push after TM reconnect");
    assert!(tm_push_idx > bc_midx);
    assert!(
        !bc_envs
            .iter()
            .any(|e| e.callback_name.as_deref() == Some("user.updateUser")),
        "TM reconnect session must emit tmUser.updateUser, not user.updateUser"
    );
    drop(client_b);
    drop(peer_obs);

    // 3. Socket C: Pure TM reconnect handshake (`tmUser.login` -> `tmUser.getUserBeforLogin` -> `tmUser.userLogin` -> `tmUser.getUser`)
    //    plus `user.ping` & `tmUser.ping` liveness on authenticated TM socket
    let ticket_c = strict_auth_account(server.http_addr, "iter9_tm_reconn_user", "TamQuoc@2026");
    let mut client_c = StrictWireClient::connect(server.tcp_addr);
    let login_c = client_c.call_rpc("tmUser.login", vec![ticket_c.login_map()], false);
    assert_eq!(login_c.err, "ok");
    assert_eq!(login_c.ret.as_str(), Some("ok"));

    let ubl_c = client_c.call_rpc("tmUser.getUserBeforLogin", vec![], false);
    assert_eq!(ubl_c.err, "ok");
    assert_eq!(
        ubl_c.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );

    let ulogin_c = client_c.call_rpc("tmUser.userLogin", vec![Value::Int(uid as i32)], false);
    assert_eq!(ulogin_c.err, "ok");
    assert_eq!(ulogin_c.ret.as_str(), Some("ok"));

    let get_user_c = client_c.call_rpc("tmUser.getUser", vec![], false);
    assert_eq!(get_user_c.err, "ok");
    assert_eq!(
        get_user_c.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );

    // `user.ping` and `tmUser.ping` liveness on authenticated TM socket
    let ping_main = client_c.call_ping("user.ping");
    assert_eq!(ping_main.err, "ping");
    assert!(ping_main.time.is_some());

    let ping_tm = client_c.call_ping("tmUser.ping");
    assert_eq!(ping_tm.err, "ping");
    assert!(ping_tm.time.is_some());

    let after_ping = client_c.call_rpc("tmUser.getUser", vec![], false);
    assert_eq!(after_ping.err, "ok");
    assert_eq!(
        after_ping.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );
    drop(client_c);

    // 4. Socket D: Main handshake (`user.login` -> `user.getUserBeforLogin` -> `user.userLogin`)
    //    immediately followed by `tmUser.enter` (idempotent TM entry on reconnect socket)
    let ticket_d = strict_auth_account(server.http_addr, "iter9_tm_reconn_user", "TamQuoc@2026");
    let mut client_d = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client_d
            .call_rpc("user.login", vec![ticket_d.login_map()], false)
            .err,
        "ok"
    );
    let ubl_d = client_d.call_rpc("user.getUserBeforLogin", vec![], false);
    assert_eq!(ubl_d.err, "ok");
    assert_eq!(
        ubl_d.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );
    assert_eq!(
        client_d
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let enter_d = client_d.call_rpc("tmUser.enter", vec![], false);
    assert_eq!(enter_d.err, "ok");
    assert_eq!(
        enter_d.ret.get_field("ret").and_then(Value::as_str),
        Some("ok")
    );
    assert_eq!(
        enter_d.ret.get_field("uid").and_then(Value::as_i64),
        Some(uid as i64)
    );
    assert_eq!(
        client_d
            .call_rpc("timeMachineCopy.getCopy", vec![Value::Int(1001)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_d.call_rpc("tmCopyDaily.getInfo", vec![], false).err,
        "ok"
    );
    let (st_envs, st_midx, st_main) = client_d.call_rpc_with_raw_ordered(
        "tmUser.buyStamina",
        vec![Value::Int(1)],
        None,
        Some("tmUser.updateUser"),
    );
    assert_eq!(st_main.err, "ok");
    assert!(
        st_envs
            .iter()
            .position(|e| e.callback_name.as_deref() == Some("tmUser.updateUser"))
            .expect("tmUser.updateUser push")
            > st_midx
    );
    drop(client_d);

    // 5. Socket E: Pure TM Stage A creation & telemetry (`tmUser.getRandomName`, `tmUser.createUser`, `tmUser.stat`, `tmUser.guideEvent`)
    let ticket_e = strict_auth_account(server.http_addr, "iter9_tm_new_char", "TamQuoc@2026");
    let mut client_e = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client_e
            .call_rpc("tmUser.login", vec![ticket_e.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_e
            .call_rpc("tmUser.getRandomName", vec![Value::Int(3), Value::Int(1)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_e
            .call_rpc(
                "tmUser.createUser",
                vec![Value::Int(1), Value::String("TmFreshHero".into())],
                false,
            )
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        client_e
            .call_rpc("tmUser.stat", vec![Value::String("enter_tm".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client_e
            .call_rpc("tmUser.guideEvent", vec![Value::Int(10)], false)
            .err,
        "ok"
    );
    let ubl_e = client_e.call_rpc("tmUser.getUserBeforLogin", vec![], false);
    assert_eq!(ubl_e.err, "ok");
    let uid_e = ubl_e
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .expect("uid_e");
    assert_eq!(
        client_e
            .call_rpc("tmUser.userLogin", vec![Value::Int(uid_e as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let gu_e = client_e.call_rpc("tmUser.getUser", vec![], false);
    assert_eq!(gu_e.err, "ok");
    assert_eq!(gu_e.ret.get_field("uid").and_then(Value::as_i64), Some(uid_e));
    drop(client_e);

    server.shutdown();
}

#[test]
fn strict_all_security_hardening_all_5_challenger_fixes() {
    let dir = TempDirGuard::new("challenger_5_fixes");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start strict_all server");

    // Create legitimate victim player (uid ~50001)
    let (mut victim, victim_uid, victim_pid) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "sec_victim_user",
        "game2900161",
        "VictimHero",
    );

    // -------------------------------------------------------------------------
    // Fix 1: Pre-auth TCP session hijack (`imperialcity.login` & `crossGuildWar.login`)
    // -------------------------------------------------------------------------
    {
        // Even while victim is online, a rogue socket without a gateway grant CANNOT hijack by uid OR pid!
        let mut rogue = StrictWireClient::connect(server.tcp_addr);
        let hijack_ic_uid = rogue.call_rpc(
            "imperialcity.login",
            vec![Value::String("game2900161".into()), Value::Int(victim_uid as i32)],
            false,
        );
        assert_eq!(hijack_ic_uid.err, "not_authenticated");
        assert_eq!(rogue.call_rpc("user.getUser", vec![], false).err, "user_not_logged_in");

        let hijack_ic_pid = rogue.call_rpc(
            "imperialcity.login",
            vec![Value::String("game2900161".into()), Value::String(victim_pid.clone())],
            false,
        );
        assert_eq!(hijack_ic_pid.err, "not_authenticated");
        assert_eq!(rogue.call_rpc("user.getUser", vec![], false).err, "user_not_logged_in");

        let hijack_cgw = rogue.call_rpc(
            "crossGuildWar.login",
            vec![Value::String("game2900161".into()), Value::Int(victim_uid as i32)],
            false,
        );
        assert_eq!(hijack_cgw.err, "not_authenticated");
        assert_eq!(rogue.call_rpc("user.getUser", vec![], false).err, "user_not_logged_in");
    }

    // Legitimate secondary socket flow (getImperialCityHost -> secondary imperialcity.login) works,
    // is single-use, and forbids non-secondary account RPCs like user.getUser!
    let host_ic = victim.call_rpc("imperialcity.getImperialCityHost", vec![], false);
    assert_eq!(host_ic.err, "ok");
    let mut rc_sock = StrictWireClient::connect(server.tcp_addr);
    let rc_login = rc_sock.call_rpc(
        "imperialcity.login",
        vec![Value::String("game2900161".into()), Value::String(victim_pid.clone())],
        false,
    );
    assert_eq!(rc_login.err, "ok");
    assert_eq!(rc_sock.call_rpc("imperialcity.enter", vec![Value::Int(100), Value::Int(100)], false).err, "ok");
    assert_eq!(rc_sock.call_rpc("user.getUser", vec![], false).err, "secondary_channel_forbidden");
    // Single-use grant: second rogue socket trying to reuse without another getImperialCityHost fails!
    let mut rogue2 = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        rogue2
            .call_rpc(
                "imperialcity.login",
                vec![Value::String("game2900161".into()), Value::String(victim_pid.clone())],
                false,
            )
            .err,
        "not_authenticated"
    );
    drop(rc_sock);

    // -------------------------------------------------------------------------
    // Fix 2: Ticket single-use replay & qid/serverID/uuid binding
    // -------------------------------------------------------------------------
    let t2 = strict_auth_account(server.http_addr, "sec_ticket_user", "TamQuoc@2026");
    let mut tamper_sock = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        tamper_sock
            .call_rpc(
                "user.login",
                vec![Value::map([
                    ("AMF", Value::Int(3)),
                    ("pid", Value::String(t2.pid.clone())),
                    ("qid", Value::String("999999999".into())),
                    ("hash", Value::String(t2.hash.clone())),
                    ("serverID", Value::String(t2.server_id.clone())),
                    ("uuid", Value::String(t2.uuid.clone())),
                ])],
                false,
            )
            .err,
        "invalid_login_hash"
    );
    assert_eq!(
        tamper_sock
            .call_rpc(
                "user.login",
                vec![Value::map([
                    ("AMF", Value::Int(3)),
                    ("pid", Value::String(t2.pid.clone())),
                    ("qid", Value::String(t2.qid.clone())),
                    ("hash", Value::String(t2.hash.clone())),
                    ("serverID", Value::String(t2.server_id.clone())),
                    ("uuid", Value::String("tampered_uuid".into())),
                ])],
                false,
            )
            .err,
        "invalid_login_hash"
    );
    assert_eq!(
        tamper_sock
            .call_rpc(
                "user.login",
                vec![Value::map([
                    ("AMF", Value::Int(3)),
                    ("pid", Value::String(t2.pid.clone())),
                    ("qid", Value::String(t2.qid.clone())),
                    ("hash", Value::String(t2.hash.clone())),
                    ("serverID", Value::String("game2900162".into())),
                    ("uuid", Value::String(t2.uuid.clone())),
                ])],
                false,
            )
            .err,
        "invalid_login_hash"
    );
    // Exact valid ticket succeeds once
    assert_eq!(
        tamper_sock.call_rpc("user.login", vec![t2.login_map()], false).err,
        "ok"
    );
    // Replay on a second socket MUST fail!
    let mut replay_sock = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        replay_sock.call_rpc("user.login", vec![t2.login_map()], false).err,
        "invalid_login_hash"
    );
    // ReconnectProxy flow: re-fetching a fresh `/phone/gethash` ticket succeeds!
    let t2_fresh = strict_auth_account(server.http_addr, "sec_ticket_user", "TamQuoc@2026");
    assert_ne!(t2_fresh.hash, t2.hash);
    assert_eq!(
        replay_sock.call_rpc("user.login", vec![t2_fresh.login_map()], false).err,
        "ok"
    );

    // -------------------------------------------------------------------------
    // Fix 3: TCP `req.token` enforced on authenticated RPCs
    // -------------------------------------------------------------------------
    let saved_victim_tok = victim.token.clone();
    victim.token = "forged_token_999".to_string();
    assert_eq!(
        victim.call_rpc("user.getUser", vec![], false).err,
        "invalid_session_token"
    );
    victim.token = "0".to_string();
    assert_eq!(
        victim.call_rpc("shop.getInfo", vec![Value::Int(1)], false).err,
        "invalid_session_token"
    );
    // Stage A post-user.login RPCs also enforce token
    let saved_tamper_tok = tamper_sock.token.clone();
    tamper_sock.token = "forged_stage_a_tok".to_string();
    assert_eq!(
        tamper_sock.call_rpc("user.getUserBeforLogin", vec![], false).err,
        "invalid_session_token"
    );
    tamper_sock.token = saved_tamper_tok;
    assert_eq!(
        tamper_sock.call_rpc("user.getUserBeforLogin", vec![], false).err,
        "ok"
    );
    victim.token = saved_victim_tok;

    // -------------------------------------------------------------------------
    // Fix 5: Negative / zero quantity rejection in `bag.sellItems`, `hero.heroLevelUp`, `shop.buy`
    // -------------------------------------------------------------------------
    let bag_before = victim.call_rpc("bag.bagInfo", vec![], false).ret;
    let (gid_16012, _) = find_bag_entry_by_tid(&bag_before, "item", 16_012).unwrap();
    let user_before = victim.call_rpc("user.getUser", vec![], false).ret;
    let copper_before = user_before.get_field("silver_num").and_then(Value::as_i64).unwrap();
    let gold_before = user_before.get_field("gold_num").and_then(Value::as_i64).unwrap();

    for bad_qty in [-5i32, 0] {
        let neg_sell = victim.call_rpc(
            "bag.sellItems",
            vec![Value::dense_array(vec![Value::dense_array(vec![
                Value::Int(gid_16012),
                Value::Int(0),
                Value::Int(bad_qty),
            ])])],
            false,
        );
        assert_eq!(neg_sell.err, "invalid_sell_quantity");
    }
    let bag_after = victim.call_rpc("bag.bagInfo", vec![], false).ret;
    assert!(
        find_bag_entry_by_tid(&bag_after, "item", 16_012).is_some(),
        "item stack must NOT be deleted when negative/zero quantity is rejected"
    );

    let heroes_before = victim.call_rpc("hero.getAllHeroes", vec![], false).ret;
    let lv_before = heroes_before
        .get_field("10000002")
        .and_then(|h| h.get_field("level"))
        .and_then(Value::as_i64)
        .unwrap();
    for bad_lv in [-5i32, 0] {
        let neg_lv = victim.call_rpc(
            "hero.heroLevelUp",
            vec![Value::Int(10_000_002), Value::Int(bad_lv)],
            false,
        );
        assert_eq!(neg_lv.err, "invalid_level_count");
    }
    let heroes_after = victim.call_rpc("hero.getAllHeroes", vec![], false).ret;
    let lv_after = heroes_after
        .get_field("10000002")
        .and_then(|h| h.get_field("level"))
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(lv_after, lv_before, "hero level must remain unchanged");

    let shop_info = victim.call_rpc("shop.getInfo", vec![Value::Int(1)], false).ret;
    let gk = shop_info
        .get_field("goods_key")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    for bad_buy in [-5i32, 0] {
        let neg_shop = victim.call_rpc(
            "shop.buy",
            vec![
                Value::Int(1),
                Value::String(gk.clone()),
                Value::Int(1),
                Value::Int(101),
                Value::Int(bad_buy),
            ],
            false,
        );
        assert_eq!(neg_shop.err, "invalid_buy_num");
    }
    let user_after = victim.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(
        user_after.get_field("silver_num").and_then(Value::as_i64),
        Some(copper_before)
    );
    assert_eq!(
        user_after.get_field("gold_num").and_then(Value::as_i64),
        Some(gold_before)
    );

    drop(victim);
    drop(tamper_sock);
    drop(replay_sock);
    server.shutdown();
}

#[test]
fn strict_all_security_hardening_user_login_ownership_and_adjacent_quantities() {
    let dir = TempDirGuard::new("challenger2_fixes");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start strict_all server");

    // -------------------------------------------------------------------------
    // Defect 1: Cross-account UID hijack & secondary-channel user.userLogin
    // -------------------------------------------------------------------------
    let (mut victim_a, uid_a, pid_a) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "c2_victim_a",
        "game2900161",
        "C2VictimA",
    );
    let (mut attacker_b, uid_b, pid_b) = strict_login_or_create_on_server(
        server.http_addr,
        server.tcp_addr,
        "c2_attacker_b",
        "game2900161",
        "C2AttackerB",
    );
    assert_ne!(uid_a, uid_b);
    assert_ne!(pid_a, pid_b);

    // 1a. Primary socket cross-account UID hijack attempts
    assert_eq!(
        attacker_b
            .call_rpc("user.userLogin", vec![Value::Int(uid_a as i32)], false)
            .err,
        "forbidden_uid"
    );
    assert_eq!(
        attacker_b
            .call_rpc("user.userLogin", vec![Value::Int(999_999)], false)
            .err,
        "forbidden_uid"
    );
    assert_eq!(
        attacker_b
            .call_rpc("user.userLogin", vec![Value::Int(-5)], false)
            .err,
        "forbidden_uid"
    );
    assert_eq!(
        attacker_b
            .call_rpc("user.userLogin", vec![Value::String("abc".into())], false)
            .err,
        "forbidden_uid"
    );
    // Attacker session MUST remain bound to uid_b
    assert_eq!(
        attacker_b
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("uid")
            .and_then(Value::as_i64),
        Some(uid_b as i64)
    );

    // 1b. Pre-userLogin primary socket cannot hijack victim UID either
    let ticket_b2 = strict_auth_account(server.http_addr, "c2_attacker_b", "TamQuoc@2026");
    let mut b2_sock = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        b2_sock
            .call_rpc("user.login", vec![ticket_b2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        b2_sock
            .call_rpc("user.userLogin", vec![Value::Int(uid_a as i32)], false)
            .err,
        "forbidden_uid"
    );
    assert_eq!(
        b2_sock.call_rpc("user.getUser", vec![], false).err,
        "user_not_logged_in"
    );
    // Own account omitted / 0 UID resolution still works cleanly
    assert_eq!(
        b2_sock
            .call_rpc("user.userLogin", vec![Value::Int(0)], false)
            .err,
        "ok"
    );
    assert_eq!(
        b2_sock
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("uid")
            .and_then(Value::as_i64),
        Some(uid_b as i64)
    );
    drop(b2_sock);

    // 1c. Cross-group ticket (same account pid_a on game2900162) cannot userLogin into uid_a (game2900161)
    let ticket_a_s162 = strict_auth_account_for_group(
        server.http_addr,
        "c2_victim_a",
        "TamQuoc@2026",
        "2900162",
    );
    let mut a_s162_sock = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        a_s162_sock
            .call_rpc("user.login", vec![ticket_a_s162.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        a_s162_sock
            .call_rpc("user.userLogin", vec![Value::Int(uid_a as i32)], false)
            .err,
        "forbidden_uid"
    );
    drop(a_s162_sock);

    // 1d. Secondary channel sockets (imperialcity.login & crossGuildWar.login) MUST reject Stage A RPCs
    assert_eq!(
        attacker_b
            .call_rpc("imperialcity.getImperialCityHost", vec![], false)
            .err,
        "ok"
    );
    let mut sec_ic = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        sec_ic
            .call_rpc(
                "imperialcity.login",
                vec![Value::String("game2900161".into()), Value::String(pid_b.clone())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        sec_ic
            .call_rpc("user.userLogin", vec![Value::Int(uid_a as i32)], false)
            .err,
        "secondary_channel_forbidden"
    );
    assert_eq!(
        sec_ic
            .call_rpc("user.userLogin", vec![Value::Int(uid_b as i32)], false)
            .err,
        "secondary_channel_forbidden"
    );
    assert_eq!(
        sec_ic.call_rpc("user.getUserBeforLogin", vec![], false).err,
        "secondary_channel_forbidden"
    );
    assert_eq!(
        sec_ic
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("SecHack".into())],
                false,
            )
            .err,
        "secondary_channel_forbidden"
    );
    assert_eq!(
        sec_ic.call_rpc("user.getUser", vec![], false).err,
        "secondary_channel_forbidden"
    );
    assert_eq!(
        sec_ic
            .call_rpc("imperialcity.enter", vec![Value::Int(100), Value::Int(100)], false)
            .err,
        "ok"
    );
    drop(sec_ic);

    assert_eq!(
        attacker_b
            .call_rpc("crossGuildWar.getHostInfo", vec![], false)
            .err,
        "ok"
    );
    let mut sec_cgw = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        sec_cgw
            .call_rpc(
                "crossGuildWar.login",
                vec![Value::String("game2900161".into()), Value::String(pid_b.clone())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        sec_cgw
            .call_rpc("user.userLogin", vec![Value::Int(uid_a as i32)], false)
            .err,
        "secondary_channel_forbidden"
    );
    drop(sec_cgw);

    // -------------------------------------------------------------------------
    // Defect 2: Adjacent quantity coercion & u32 integer truncation
    // -------------------------------------------------------------------------
    assert_eq!(
        victim_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/gold 50000".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/silver 100000".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/item 22102 10".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/item 10014 10".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/item 10028 5".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/item 33001 5".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/item 33002 5".into())],
                false,
            )
            .err,
        "ok"
    );

    let bag_0 = victim_a.call_rpc("bag.bagInfo", vec![], false).ret;
    let (gid_22102, iid_22102) = find_bag_entry_by_tid(&bag_0, "item", 22_102).unwrap();
    let (gid_16012, iid_16012) = find_bag_entry_by_tid(&bag_0, "item", 16_012).unwrap();
    let qty_22102_before = bag_0
        .get_field("item")
        .and_then(|m| m.get_field(&gid_22102.to_string()))
        .and_then(|it| it.get_field("item_num"))
        .and_then(Value::as_i64)
        .unwrap();
    let qty_16012_before = bag_0
        .get_field("item")
        .and_then(|m| m.get_field(&gid_16012.to_string()))
        .and_then(|it| it.get_field("item_num"))
        .and_then(Value::as_i64)
        .unwrap();
    let arm_bag = bag_0.get_field("arm").unwrap();
    let arm_id = match arm_bag {
        Value::Object(m) => m
            .iter()
            .next()
            .and_then(|(_, it)| it.get_field("item_id"))
            .and_then(Value::as_i64)
            .unwrap(),
        _ => panic!("expected arm item in starter bag"),
    };
    let user_0 = victim_a.call_rpc("user.getUser", vec![], false).ret;
    let gold_0 = user_0.get_field("gold_num").and_then(Value::as_i64).unwrap();
    let copper_0 = user_0.get_field("silver_num").and_then(Value::as_i64).unwrap();
    let arm_max_0 = bag_0
        .get_field("gridMaxNum")
        .and_then(|g| g.get_field("arm"))
        .and_then(Value::as_i64)
        .unwrap();

    let bad_vals: Vec<Value> = vec![
        Value::Int(0),
        Value::Int(-5),
        Value::String("abc".into()),
        Value::Double(4_294_967_296.0),
        Value::Double(4_294_967_297.0),
    ];

    for bad in &bad_vals {
        // bag.sellItem (scalar)
        assert_eq!(
            victim_a
                .call_rpc(
                    "bag.sellItem",
                    vec![
                        Value::Int(gid_16012),
                        Value::Double(iid_16012 as f64),
                        bad.clone(),
                    ],
                    false,
                )
                .err,
            "invalid_sell_quantity"
        );
        // bag.useItem (2-arg and 3-arg legacy)
        assert_eq!(
            victim_a
                .call_rpc("bag.useItem", vec![Value::Int(gid_22102), bad.clone()], false)
                .err,
            "invalid_item_count"
        );
        assert_eq!(
            victim_a
                .call_rpc(
                    "bag.useItem",
                    vec![
                        Value::Int(gid_22102),
                        Value::Double(iid_22102 as f64),
                        bad.clone(),
                    ],
                    false,
                )
                .err,
            "invalid_item_count"
        );
        // exchange.useItemInBagByTpl
        assert_eq!(
            victim_a
                .call_rpc(
                    "exchange.useItemInBagByTpl",
                    vec![Value::Int(22_102), bad.clone()],
                    false,
                )
                .err,
            "invalid_item_count"
        );
        // bag.openGridByGold (both arg orders) & bag.openGridByItem
        assert_eq!(
            victim_a
                .call_rpc(
                    "bag.openGridByGold",
                    vec![Value::String("arm".into()), bad.clone()],
                    false,
                )
                .err,
            "invalid_expand_count"
        );
        assert_eq!(
            victim_a
                .call_rpc(
                    "bag.openGridByGold",
                    vec![bad.clone(), Value::String("arm".into())],
                    false,
                )
                .err,
            "invalid_expand_count"
        );
        assert_eq!(
            victim_a
                .call_rpc(
                    "bag.openGridByItem",
                    vec![Value::String("arm".into()), Value::Int(10_028), bad.clone()],
                    false,
                )
                .err,
            "invalid_expand_count"
        );
        // exchange.openRandgiftBoxByKey & ByGold
        assert_eq!(
            victim_a
                .call_rpc(
                    "exchange.openRandgiftBoxByKey",
                    vec![Value::Int(33_001), bad.clone()],
                    false,
                )
                .err,
            "invalid_open_count"
        );
        assert_eq!(
            victim_a
                .call_rpc(
                    "exchange.openRandgiftBoxByGold",
                    vec![Value::Int(33_001), bad.clone()],
                    false,
                )
                .err,
            "invalid_open_count"
        );
        // forge.upgradeArm (scalar and map)
        assert_eq!(
            victim_a
                .call_rpc(
                    "forge.upgradeArm",
                    vec![Value::Double(arm_id as f64), bad.clone()],
                    false,
                )
                .err,
            "invalid_upgrade_levels"
        );
        assert_eq!(
            victim_a
                .call_rpc(
                    "forge.upgradeArm",
                    vec![
                        Value::Double(arm_id as f64),
                        Value::map([("10014", bad.clone())]),
                    ],
                    false,
                )
                .err,
            "invalid_material_count"
        );
        // Sibling quantity endpoints
        assert_eq!(
            victim_a
                .call_rpc("user.buyCopper", vec![bad.clone()], false)
                .err,
            "invalid_buy_count"
        );
        assert_eq!(
            victim_a
                .call_rpc("user.buyExecution", vec![bad.clone()], false)
                .err,
            "invalid_buy_count"
        );
        assert_eq!(
            victim_a
                .call_rpc("user.openHeroBag", vec![bad.clone()], false)
                .err,
            "invalid_expand_count"
        );
        assert_eq!(
            victim_a
                .call_rpc(
                    "exchange.composeHero",
                    vec![Value::Int(50_101), bad.clone()],
                    false,
                )
                .err,
            "invalid_compose_count"
        );
    }

    // Empty material map in forge.upgradeArm must also fail instead of falling through
    assert_eq!(
        victim_a
            .call_rpc(
                "forge.upgradeArm",
                vec![Value::Double(arm_id as f64), Value::map(Vec::<(&str, Value)>::new())],
                false,
            )
            .err,
        "empty_material_map"
    );

    // Verify ZERO state mutation after all rejected probes
    let bag_1 = victim_a.call_rpc("bag.bagInfo", vec![], false).ret;
    let qty_22102_after = bag_1
        .get_field("item")
        .and_then(|m| m.get_field(&gid_22102.to_string()))
        .and_then(|it| it.get_field("item_num"))
        .and_then(Value::as_i64)
        .unwrap();
    let qty_16012_after = bag_1
        .get_field("item")
        .and_then(|m| m.get_field(&gid_16012.to_string()))
        .and_then(|it| it.get_field("item_num"))
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(qty_22102_after, qty_22102_before);
    assert_eq!(qty_16012_after, qty_16012_before);
    let user_1 = victim_a.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(user_1.get_field("gold_num").and_then(Value::as_i64), Some(gold_0));
    assert_eq!(user_1.get_field("silver_num").and_then(Value::as_i64), Some(copper_0));
    assert_eq!(
        bag_1
            .get_field("gridMaxNum")
            .and_then(|g| g.get_field("arm"))
            .and_then(Value::as_i64),
        Some(arm_max_0)
    );

    // Verify omitted / null optional defaults & valid positive quantities still succeed cleanly
    assert_eq!(
        victim_a
            .call_rpc("bag.useItem", vec![Value::Int(gid_22102)], false)
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc("bag.useItem", vec![Value::Int(gid_22102), Value::Null], false)
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "exchange.useItemInBagByTpl",
                vec![Value::Int(22_102)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "bag.openGridByGold",
                vec![Value::String("arm".into())],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "exchange.openRandgiftBoxByKey",
                vec![Value::Int(33_001)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "forge.upgradeArm",
                vec![Value::Double(arm_id as f64)],
                false,
            )
            .err,
        "ok"
    );
    assert_eq!(
        victim_a
            .call_rpc(
                "bag.sellItem",
                vec![
                    Value::Int(gid_16012),
                    Value::Double(iid_16012 as f64),
                    Value::Int(1),
                ],
                false,
            )
            .err,
        "ok"
    );

    drop(victim_a);
    drop(attacker_b);
    server.shutdown();
}

#[test]
fn m4_t2_challenger_4_findings_regression_strict_all() {
    let tmp = TempDirGuard::new("m4_t2_challenger_4");
    let cfg = DaemonConfig::strict_all(tmp.path.clone());
    let server = RunningServer::start(cfg).expect("start strict RunningServer");

    // 1. F1: Guest account created via /api/login/createUser/guest MUST NOT be hijackable
    //    via /api/login/auth/account with guest_<12hex> and an arbitrary password.
    let device_id = "victim_device_secret_12345";
    let ts = "1795600001";
    let gsig = compute_guest_auth_sig(DEFAULT_AUTH_SECRET, DEFAULT_GTSDK_GAME_ID, device_id, ts);
    let (_, _, guest_json) = raw_http_get(
        server.http_addr,
        &format!(
            "/api/login/createUser/guest?deviceID={device_id}&gameID={DEFAULT_GTSDK_GAME_ID}&timestamp={ts}&sig={gsig}"
        ),
        &[],
    );
    assert_eq!(
        guest_json.get("errornu").and_then(JsonValue::as_str),
        Some("0")
    );
    let guest_uname = format!("guest_{}", &md5_hex(device_id)[..12]);
    let wrong_pw_md5 = md5_hex("TotallyWrongPassword999!");
    let asig = compute_account_auth_sig(
        DEFAULT_AUTH_SECRET,
        DEFAULT_GTSDK_GAME_ID,
        &guest_uname,
        &wrong_pw_md5,
        ts,
    );
    let (_, hijack_cookies, hijack_json) = raw_http_get(
        server.http_addr,
        &format!(
            "/api/login/auth/account?u={guest_uname}&p={wrong_pw_md5}&gameID={DEFAULT_GTSDK_GAME_ID}&timestamp={ts}&sig={asig}"
        ),
        &[],
    );
    assert_eq!(
        hijack_json.get("returnCode").and_then(JsonValue::as_str),
        Some("-1"),
        "guest account login via /api/login/auth/account must be rejected: {hijack_json:?}"
    );
    assert!(hijack_json.get("sessionID").is_none());
    assert!(
        hijack_cookies.is_empty(),
        "rejected guest takeover must not issue session cookies"
    );

    // Legitimate guest recovery with real deviceID still works cleanly
    let ticket = strict_auth_guest(server.http_addr, device_id);
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("M4T2Hero".into())],
                false
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // 2. F4: GM /gold & /silver with i64::MAX must saturate cleanly (never wrap to 0)
    assert_eq!(
        client
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/gold 88888".into())],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "chat.sendWorld",
                vec![
                    Value::Int(1),
                    Value::String(format!("/gold {}", i64::MAX))
                ],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "chat.sendWorld",
                vec![
                    Value::Int(1),
                    Value::String(format!("/silver {}", i64::MAX))
                ],
                false
            )
            .err,
        "ok"
    );
    let after_gm = client.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(
        after_gm.get_field("gold").and_then(Value::as_i64),
        Some(i64::MAX)
    );
    assert_eq!(parse_copper(&after_gm), 2_000_000_000);

    // 3. F5: Locked stages and locked chapters must be rejected on copy.attack and copy.pass
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_102)], false)
            .err,
        "stage_locked"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100_102), Value::empty_array()],
                false
            )
            .err,
        "stage_locked"
    );
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1002), Value::Int(100_201)], false)
            .err,
        "chapter_locked"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1002), Value::Int(100_201), Value::empty_array()],
                false
            )
            .err,
        "chapter_locked"
    );
    // Calling copy.getCopy([1002]) must not unlock chapter 1002
    let _ = client.call_rpc("copy.getCopy", vec![Value::Int(1002)], false);
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1002), Value::Int(100_201)], false)
            .err,
        "chapter_locked"
    );
    // Stage 100101 succeeds, then 100102 unlocks
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100_101), Value::empty_array()],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_102)], false)
            .err,
        "ok"
    );

    // 4. F6: heroGold.toGold / forge.toWash on nonexistent target must fail and preserve copper
    let copper_before = parse_copper(&client.call_rpc("user.getUser", vec![], false).ret);
    assert_eq!(
        client
            .call_rpc("heroGold.toGold", vec![Value::Int(99_999_999)], false)
            .err,
        "hero_not_found"
    );
    assert_eq!(
        client
            .call_rpc("forge.toWash", vec![Value::Int(99_999_999)], false)
            .err,
        "item_not_found"
    );
    let copper_after = parse_copper(&client.call_rpc("user.getUser", vec![], false).ret);
    assert_eq!(
        copper_after, copper_before,
        "missing promotion target must not burn copper"
    );

    // 5. Optional LOW (M4.1 Caveat 1): arena.buyAtkNum([-1]) must fail cleanly without spending Gold
    assert_eq!(
        client
            .call_rpc("arena.buyAtkNum", vec![Value::Int(-1)], false)
            .err,
        "invalid_buy_num"
    );

    drop(client);
    server.shutdown();
}

#[test]
fn m4_t3_challenger_3_cross_feature_defects_regression_strict_all() {
    let dir = TempDirGuard::new("m4_t3_challenger_3_defects");
    let cfg = DaemonConfig {
        http_bind: "127.0.0.1:0".to_string(),
        tcp_bind: "127.0.0.1:0".to_string(),
        data_dir: dir.path.clone(),
        strict_session: true,
        strict_sign: true,
        strict_auth_sig: true,
        strict_auth_token: true,
        verify_tickets: true,
        strict_rpc: true,
        ..DaemonConfig::default()
    };

    let server = RunningServer::start(cfg.clone()).expect("start strict_all server");

    // 1. F1xF2xF8: Register password account + guest account, create characters, mutate gold
    let victim_user = "probe_vic_a";
    let victim_pw = "VicPassword1!";
    let vic_ticket = strict_auth_account(server.http_addr, victim_user, victim_pw);
    let mut vic_client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        vic_client
            .call_rpc("user.login", vec![vic_ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        vic_client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("VicProbeA".into())],
                false
            )
            .err,
        "ok"
    );
    let vic_uid = vic_client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        vic_client
            .call_rpc("user.userLogin", vec![Value::Int(vic_uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        vic_client
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/gold 54321".into())],
                false
            )
            .err,
        "ok"
    );
    let vic_gold = vic_client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(vic_gold, 143_209);

    // 2. F4xF7xF8 (Direction A: Mail -> Reward blocked): welcome (50001/80001) + GM /mail (50002/80002)
    assert_eq!(
        vic_client
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/mail 16012 3".into())],
                false
            )
            .err,
        "ok"
    );
    let draw_all = vic_client.call_rpc("mail.drawAllMailItems", vec![], false);
    assert_eq!(draw_all.err, "ok");
    let vic_gold_after_mail = vic_client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(vic_gold_after_mail, 143_209 + 10_000 + 500);
    // Reward list must now be empty and claiming 80001/80002 must fail
    let rl_after_mail = vic_client
        .call_rpc(
            "reward.getRewardList",
            vec![Value::Int(0), Value::Int(50)],
            false,
        )
        .ret;
    assert!(matches!(
        rl_after_mail,
        Value::Array { ref dense, ref assoc } if dense.is_empty() && assoc.is_empty()
    ));
    assert_eq!(
        vic_client
            .call_rpc(
                "reward.receiveByRidArr",
                vec![Value::dense_array(vec![Value::Int(80001), Value::Int(80002)])],
                false
            )
            .err,
        "reward_not_found_or_claimed"
    );
    assert_eq!(
        vic_client
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("gold")
            .and_then(Value::as_i64),
        Some(vic_gold_after_mail)
    );

    // 3. F4xF7xF8 (Direction B: Reward -> Mail blocked) + F5xF6xF8 (copy.sweep level-up) on Player B
    let guest_dev = "m4t3_guest_dev";
    let b_ticket = strict_auth_guest(server.http_addr, guest_dev);
    let mut b_client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        b_client
            .call_rpc("user.login", vec![b_ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        b_client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("ProbeB2".into())],
                false
            )
            .err,
        "ok"
    );
    let b_uid = b_client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        b_client
            .call_rpc("user.userLogin", vec![Value::Int(b_uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        b_client
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/mail 16012 3".into())],
                false
            )
            .err,
        "ok"
    );
    let b_mails = b_client.call_rpc("mail.getMailList", vec![], false).ret;
    let b_first_mid = match b_mails {
        Value::Array { ref dense, .. } => dense[0].get_field("mid").and_then(Value::as_i64).unwrap() as i32,
        _ => panic!("expected mail array"),
    };
    let b_rl = b_client
        .call_rpc(
            "reward.getRewardList",
            vec![Value::Int(0), Value::Int(50)],
            false,
        )
        .ret;
    let Value::Array { dense: b_bundles, .. } = b_rl else {
        panic!("expected reward array");
    };
    assert_eq!(b_bundles.len(), 2);
    let rids: Vec<Value> = b_bundles
        .iter()
        .map(|b| Value::Int(b.get_field("rid").and_then(Value::as_i64).unwrap() as i32))
        .collect();
    assert_eq!(
        b_client
            .call_rpc("reward.receiveByRidArr", vec![Value::dense_array(rids)], false)
            .err,
        "ok"
    );
    let b_gold_after_reward = b_client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(b_gold_after_reward, 88_888 + 10_000 + 500);
    // Drawing mail items afterwards must be rejected / empty
    assert_eq!(
        b_client
            .call_rpc("mail.drawMailItems", vec![Value::Int(b_first_mid)], false)
            .err,
        "mail_items_already_drawn"
    );
    let b_draw_all = b_client.call_rpc("mail.drawAllMailItems", vec![], false);
    assert_eq!(b_draw_all.err, "ok");
    assert!(matches!(
        b_draw_all.ret.get_field("drawn_mids"),
        Some(Value::Array { dense, assoc }) if dense.is_empty() && assoc.is_empty()
    ));
    assert_eq!(
        b_client
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("gold")
            .and_then(Value::as_i64),
        Some(b_gold_after_reward)
    );

    // 4. F5xF6xF8: copy.pass through 100106 then copy.sweep x10 must trigger level-up
    for st in [100_101, 100_102, 100_103, 100_105, 100_106] {
        assert_eq!(
            b_client
                .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(st)], false)
                .err,
            "ok"
        );
        assert_eq!(
            b_client
                .call_rpc(
                    "copy.pass",
                    vec![Value::Int(1001), Value::Int(st), Value::empty_array()],
                    false
                )
                .err,
            "ok"
        );
    }
    let exp_curve = gserver_data::exp_curve_by_id(1).expect("protagonist exp curve 1");
    let pre_sweep = b_client.call_rpc("user.getUser", vec![], false).ret;
    let lv_pre = pre_sweep.get_field("level").and_then(Value::as_i64).unwrap();
    assert!(lv_pre > 10, "5 copy.pass calls must level up past 10, got {lv_pre}");
    let sweep_res = b_client.call_rpc(
        "copy.sweep",
        vec![Value::Int(1001), Value::Int(100_101), Value::Int(10), Value::Int(1)],
        false,
    );
    assert_eq!(sweep_res.err, "ok");
    let post_sweep = b_client.call_rpc("user.getUser", vec![], false).ret;
    let lv_post = post_sweep.get_field("level").and_then(Value::as_i64).unwrap();
    let exp_post = post_sweep.get_field("exp").and_then(Value::as_i64).unwrap();
    assert!(
        lv_post > lv_pre,
        "copy.sweep must advance level past {lv_pre}, got lv={lv_post} exp={exp_post}"
    );
    let min_exp_post = exp_curve.total_exp_for_level(lv_post as u32) as i64;
    let next_exp_post = exp_curve.total_exp_for_level((lv_post + 1) as u32) as i64;
    assert!(
        exp_post >= min_exp_post && exp_post < next_exp_post,
        "cumulative exp={exp_post} must lie in [{min_exp_post}, {next_exp_post}) for level={lv_post}"
    );

    drop(vic_client);
    drop(b_client);
    server.shutdown();

    // Verify accounts.json stores salted pbkdf2_sha256 hash and NOT raw password/MD5
    let acct_txt = fs::read_to_string(dir.path.join("accounts.json")).unwrap();
    assert!(acct_txt.contains("pbkdf2_sha256$1000$"));
    assert!(!acct_txt.contains(victim_pw));
    assert!(!acct_txt.contains(&md5_hex(victim_pw)));

    // === COLD RESTART ===
    let server2 = RunningServer::start(cfg).expect("cold restart strict_all server");

    // Wrong password after cold restart MUST be rejected and NOT overwrite password
    let ts = "1795502000";
    let wrong_pw_md5 = md5_hex("COMPLETELY_WRONG_PW_999");
    let wrong_sig = compute_account_auth_sig(
        DEFAULT_AUTH_SECRET,
        DEFAULT_GTSDK_GAME_ID,
        victim_user,
        &wrong_pw_md5,
        ts,
    );
    let (_, wrong_cookies, wrong_json) = raw_http_get(
        server2.http_addr,
        &format!(
            "/api/login/auth/account?u={victim_user}&p={wrong_pw_md5}&gameID={DEFAULT_GTSDK_GAME_ID}&timestamp={ts}&sig={wrong_sig}"
        ),
        &[],
    );
    assert_eq!(wrong_json.get("returnCode").and_then(JsonValue::as_str), Some("-1"));
    assert!(wrong_json.get("sessionID").is_none());
    assert!(wrong_cookies.is_empty());

    // Duplicate registration of victim_user after restart MUST be rejected
    let (_, _, reg_dup) = raw_http_get(
        server2.http_addr,
        &format!("/api/login/register?username={victim_user}&password=AttackerPw999"),
        &[],
    );
    assert_eq!(reg_dup.get("returnCode").and_then(JsonValue::as_str), Some("-2"));

    // Legitimate owner still logs in cleanly with real password and enters victim's character
    let owner_ticket = strict_auth_account(server2.http_addr, victim_user, victim_pw);
    let mut owner_client = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        owner_client
            .call_rpc("user.login", vec![owner_ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        owner_client
            .call_rpc("user.userLogin", vec![Value::Int(vic_uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    assert_eq!(
        owner_client
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("gold")
            .and_then(Value::as_i64),
        Some(vic_gold_after_mail)
    );
    // Mail->Reward exclusion survives cold restart
    assert_eq!(
        owner_client
            .call_rpc(
                "reward.receiveByRidArr",
                vec![Value::dense_array(vec![Value::Int(80001), Value::Int(80002)])],
                false
            )
            .err,
        "reward_not_found_or_claimed"
    );
    drop(owner_client);

    // Guest takeover via auth_account after cold restart rejected; guest device recovery succeeds
    let guest_uname = format!("guest_{}", &md5_hex(guest_dev)[..12]);
    let g_hijack_sig = compute_account_auth_sig(
        DEFAULT_AUTH_SECRET,
        DEFAULT_GTSDK_GAME_ID,
        &guest_uname,
        &wrong_pw_md5,
        ts,
    );
    let (_, _, g_hijack) = raw_http_get(
        server2.http_addr,
        &format!(
            "/api/login/auth/account?u={guest_uname}&p={wrong_pw_md5}&gameID={DEFAULT_GTSDK_GAME_ID}&timestamp={ts}&sig={g_hijack_sig}"
        ),
        &[],
    );
    assert_eq!(g_hijack.get("returnCode").and_then(JsonValue::as_str), Some("-1"));

    let b_ticket2 = strict_auth_guest(server2.http_addr, guest_dev);
    let mut b_client2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        b_client2
            .call_rpc("user.login", vec![b_ticket2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        b_client2
            .call_rpc("user.userLogin", vec![Value::Int(b_uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let b_cold_user = b_client2.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(b_cold_user.get_field("gold").and_then(Value::as_i64), Some(b_gold_after_reward));
    assert_eq!(b_cold_user.get_field("level").and_then(Value::as_i64), Some(lv_post));
    assert_eq!(b_cold_user.get_field("exp").and_then(Value::as_i64), Some(exp_post));
    // Reward->Mail exclusion survives cold restart
    assert_eq!(
        b_client2
            .call_rpc("mail.drawMailItems", vec![Value::Int(b_first_mid)], false)
            .err,
        "mail_items_already_drawn"
    );
    assert_eq!(
        b_client2
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("gold")
            .and_then(Value::as_i64),
        Some(b_gold_after_reward)
    );

    drop(b_client2);
    server2.shutdown();
}

#[test]
fn m4_t3_duplicate_rid_intra_batch_grants_strictly_once_and_persists() {
    let dir = TempDirGuard::new("m4_t3_dup_rid");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg.clone()).expect("start strict_all server");

    let dev = "m4t3_dup_rid_dev";
    let ticket = strict_auth_guest(server.http_addr, dev);
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("DupRidHero".into())],
                false
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    let user0 = client.call_rpc("user.getUser", vec![], false).ret;
    let gold0 = user0.get_field("gold").and_then(Value::as_i64).unwrap();
    let bag0 = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let qty0 = sum_bag_template_count(&bag0, "item", 16012);

    // 1. Welcome bundle via reward.receiveByRidArr([[rid, rid, rid]]) must grant 1x
    let rl1 = client
        .call_rpc("reward.getRewardList", vec![Value::Int(0), Value::Int(50)], false)
        .ret;
    let Value::Array { dense: b1, .. } = rl1 else {
        panic!("expected reward array");
    };
    assert_eq!(b1.len(), 1);
    let rid1 = b1[0].get_field("rid").and_then(Value::as_i64).unwrap() as i32;
    let mails1 = client.call_rpc("mail.getMailList", vec![], false).ret;
    let Value::Array { dense: m1_arr, .. } = mails1 else {
        panic!("expected mail array");
    };
    let mid1 = m1_arr[0].get_field("mid").and_then(Value::as_i64).unwrap() as i32;

    let dup_claim = client.call_rpc(
        "reward.receiveByRidArr",
        vec![Value::dense_array(vec![
            Value::Int(rid1),
            Value::Int(rid1),
            Value::Int(rid1),
        ])],
        false,
    );
    assert_eq!(dup_claim.err, "ok");
    match dup_claim.ret.get_field("claimed_rids") {
        Some(Value::Array { dense, .. }) => {
            assert_eq!(dense.len(), 1);
            assert_eq!(dense[0].as_i64(), Some(i64::from(rid1)));
        }
        other => panic!("expected 1-element claimed_rids, got {other:?}"),
    }

    let user1 = client.call_rpc("user.getUser", vec![], false).ret;
    let gold1 = user1.get_field("gold").and_then(Value::as_i64).unwrap();
    let bag1 = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let qty1 = sum_bag_template_count(&bag1, "item", 16012);
    assert_eq!(gold1, gold0 + 10_000);
    assert_eq!(qty1, qty0 + 10);

    // Paired mail must be marked drawn, and duplicate re-claim rejected
    assert_eq!(
        client
            .call_rpc("mail.drawMailItems", vec![Value::Int(mid1)], false)
            .err,
        "mail_items_already_drawn"
    );
    assert_eq!(
        client
            .call_rpc(
                "reward.receiveByRidArr",
                vec![Value::dense_array(vec![Value::Int(rid1), Value::Int(rid1)])],
                false
            )
            .err,
        "reward_not_found_or_claimed"
    );

    // 2. GM /mail bundle via tmReward.receiveByRidArr([[rid2, rid2, rid2, rid2]]) must grant 1x
    assert_eq!(
        client
            .call_rpc(
                "chat.sendWorld",
                vec![Value::Int(1), Value::String("/mail 16012 3".into())],
                false
            )
            .err,
        "ok"
    );
    let rl2 = client
        .call_rpc("reward.getRewardList", vec![Value::Int(0), Value::Int(50)], false)
        .ret;
    let Value::Array { dense: b2, .. } = rl2 else {
        panic!("expected reward array");
    };
    assert_eq!(b2.len(), 1);
    let rid2 = b2[0].get_field("rid").and_then(Value::as_i64).unwrap() as i32;
    let mails2 = client.call_rpc("mail.getMailList", vec![], false).ret;
    let Value::Array { dense: m2_arr, .. } = mails2 else {
        panic!("expected mail array");
    };
    let mid2 = m2_arr[0].get_field("mid").and_then(Value::as_i64).unwrap() as i32;

    let tm_dup_claim = client.call_rpc(
        "tmReward.receiveByRidArr",
        vec![Value::dense_array(vec![
            Value::Int(rid2),
            Value::Int(rid2),
            Value::Int(rid2),
            Value::Int(rid2),
        ])],
        false,
    );
    assert_eq!(tm_dup_claim.err, "ok");
    match tm_dup_claim.ret.get_field("claimed_rids") {
        Some(Value::Array { dense, .. }) => {
            assert_eq!(dense.len(), 1);
            assert_eq!(dense[0].as_i64(), Some(i64::from(rid2)));
        }
        other => panic!("expected 1-element claimed_rids, got {other:?}"),
    }

    let user2 = client.call_rpc("user.getUser", vec![], false).ret;
    let gold2 = user2.get_field("gold").and_then(Value::as_i64).unwrap();
    let bag2 = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let qty2 = sum_bag_template_count(&bag2, "item", 16012);
    assert_eq!(gold2, gold1 + 500);
    assert_eq!(qty2, qty1 + 3);

    assert_eq!(
        client
            .call_rpc("tmMail.drawMailItems", vec![Value::Int(mid2)], false)
            .err,
        "mail_items_already_drawn"
    );
    assert_eq!(
        client
            .call_rpc("mail.drawMailItems", vec![Value::Int(mid2)], false)
            .err,
        "mail_items_already_drawn"
    );

    drop(client);
    server.shutdown();

    // 3. Cold restart must persist 1x balances and keep rid1/rid2 & mid1/mid2 blocked
    let server2 = RunningServer::start(cfg).expect("cold restart strict_all server");
    let ticket2 = strict_auth_guest(server2.http_addr, dev);
    let mut client2 = StrictWireClient::connect(server2.tcp_addr);
    assert_eq!(
        client2
            .call_rpc("user.login", vec![ticket2.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client2
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    let cold_user = client2.call_rpc("user.getUser", vec![], false).ret;
    assert_eq!(cold_user.get_field("gold").and_then(Value::as_i64), Some(gold2));
    let cold_bag = client2.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(sum_bag_template_count(&cold_bag, "item", 16012), qty2);
    assert_eq!(
        client2
            .call_rpc(
                "reward.receiveByRidArr",
                vec![Value::dense_array(vec![Value::Int(rid1), Value::Int(rid2)])],
                false
            )
            .err,
        "reward_not_found_or_claimed"
    );
    assert_eq!(
        client2
            .call_rpc(
                "tmReward.receiveByRidArr",
                vec![Value::dense_array(vec![Value::Int(rid2), Value::Int(rid2)])],
                false
            )
            .err,
        "reward_not_found_or_claimed"
    );
    assert_eq!(
        client2
            .call_rpc("mail.drawMailItems", vec![Value::Int(mid1)], false)
            .err,
        "mail_items_already_drawn"
    );
    assert_eq!(
        client2
            .call_rpc("mail.drawMailItems", vec![Value::Int(mid2)], false)
            .err,
        "mail_items_already_drawn"
    );

    drop(client2);
    server2.shutdown();
}

#[test]
fn m4_t5_tier5_adversarial_hardening_regression_strict_all() {
    let dir = TempDirGuard::new("m4_t5_tier5_hardening");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start strict_all server");

    let dev = "m4t5_adversarial_dev";
    let ticket = strict_auth_guest(server.http_addr, dev);
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Tier5Hero".into())],
                false
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    // NEW-1: shop.buy([8, "", 18, 18, u32::MAX]) on normal gold must reject cleanly in < 50ms (no DoS hang)
    let t_new1 = std::time::Instant::now();
    let new1_resp = client.call_rpc(
        "shop.buy",
        vec![
            Value::Int(8),
            Value::String(String::new()),
            Value::Int(18),
            Value::Int(18),
            Value::Double(f64::from(u32::MAX)),
        ],
        false,
    );
    assert_eq!(new1_resp.err, "not_enough_gold");
    assert!(
        t_new1.elapsed() < std::time::Duration::from_millis(50),
        "NEW-1 shop.buy u32::MAX took {:?}",
        t_new1.elapsed()
    );

    // Level up & fund player for all subsystem checks
    for gm in ["/level 110", "/gold 500000000000", "/item 14374 20", "/heal"] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(gm.into())],
                    false
                )
                .err,
            "ok"
        );
    }

    // CB-7: copy.getCopy(1002) on locked chapter must NOT synthesize fake va_copy['100201']
    let c1002 = client
        .call_rpc("copy.getCopy", vec![Value::Int(1002)], false)
        .ret;
    assert!(
        c1002
            .get_field("va_copy")
            .and_then(|v| v.get_field("100201"))
            .is_none(),
        "locked chapter 1002 must not synthesize fake va_copy['100201']"
    );

    // CG-3: All 9 Lv100+ MainLoading bootstrap RPCs succeed under --strict-all
    for method in [
        "armHouse.getInfo",
        "twinsBattle.getBaseInfo",
        "furnacesTreasures.getInfo",
        "crossServerRobGrain.getInfo",
        "ploy.getInfo",
        "greatSeal.getInfo",
        "tmPloy.getInfo",
        "tmCrossServerRobGrain.getInfo",
        "tmGreatSeal.getInfo",
    ] {
        let resp = client.call_rpc(method, vec![], false);
        assert_eq!(resp.err, "ok", "{method} failed under --strict-all");
    }

    // CB-8: bag.sellItems with invalid assoc["0"] must error without selling valid dense entry
    let bag_before = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let (gid_16012, _) = find_bag_entry_by_tid(&bag_before, "item", 16_012).unwrap();
    let count_16012_before = sum_bag_template_count(&bag_before, "item", 16_012);
    let mixed_sell = client.call_rpc(
        "bag.sellItems",
        vec![Value::Array {
            dense: vec![Value::dense_array(vec![
                Value::Int(gid_16012),
                Value::Int(1),
            ])],
            assoc: vec![(
                "0".to_string(),
                Value::dense_array(vec![Value::Int(0), Value::Int(1)]),
            )],
        }],
        false,
    );
    assert_eq!(mixed_sell.err, "invalid_sell_entry");
    let bag_after = client.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(
        sum_bag_template_count(&bag_after, "item", 16_012),
        count_16012_before
    );

    // CB-4: 4 engine.rs buy RPCs, dailyDiscount.redeem, and copy.attack/pass >u32::MAX rejection
    let gold_before_cb4 = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    let bad_inputs = [
        Value::Int(0),
        Value::Int(-5),
        Value::String("abc".into()),
        Value::Double((1u64 << 32) as f64),
        Value::Double(((1u64 << 32) + 1) as f64),
    ];
    for method in [
        "awakeCopy.buyNum",
        "rebel.buyRebelAtkNum",
        "devilCopy.buyAttackTimes",
        "soaringCopy.buyAttackTimes",
    ] {
        for bad in &bad_inputs {
            assert_eq!(
                client.call_rpc(method, vec![bad.clone()], false).err,
                "invalid_buy_num",
                "{method} failed on {bad:?}"
            );
        }
    }
    for bad in &bad_inputs {
        assert_eq!(
            client
                .call_rpc("dailyDiscount.redeem", vec![Value::Int(15), bad.clone()], false)
                .err,
            "invalid_buy_num",
            "dailyDiscount.redeem failed on {bad:?}"
        );
    }
    assert_eq!(
        client
            .call_rpc(
                "dailyDiscount.redeem",
                vec![Value::Int(15), Value::Int(100)],
                false
            )
            .err,
        "invalid_buy_num"
    );
    let gold_after_cb4 = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(gold_after_cb4, gold_before_cb4);
    assert_eq!(
        client
            .call_rpc(
                "copy.attack",
                vec![Value::Double(((1u64 << 32) + 1001) as f64), Value::Int(100_101)],
                false
            )
            .err,
        "invalid_copy_stage"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Double(((1u64 << 32) + 100_101) as f64)],
                false
            )
            .err,
        "invalid_copy_stage"
    );

    // CB-2: u32::MAX wrap protection across scoreShop/limitShop/weekendShop/babeltowerShop & buy_* RPCs
    assert_eq!(
        client
            .call_rpc("scoreShop.buy", vec![Value::Int(1), Value::Int(1)], false)
            .err,
        "ok"
    );
    let item_17002_before = sum_bag_template_count(
        &client.call_rpc("bag.bagInfo", vec![], false).ret,
        "item",
        17_002,
    );
    assert_ne!(
        client
            .call_rpc(
                "scoreShop.buy",
                vec![Value::Int(1), Value::Double(f64::from(u32::MAX))],
                false
            )
            .err,
        "ok"
    );
    let item_17002_after = sum_bag_template_count(
        &client.call_rpc("bag.bagInfo", vec![], false).ret,
        "item",
        17_002,
    );
    assert_eq!(item_17002_after, item_17002_before);
    for (m, first_args, overflow_args) in [
        (
            "limitShop.buy",
            vec![Value::Int(1), Value::Int(1)],
            vec![Value::Int(1), Value::Double(f64::from(u32::MAX))],
        ),
        (
            "weekendShop.buy",
            vec![Value::Int(1), Value::Int(1)],
            vec![Value::Int(1), Value::Double(f64::from(u32::MAX))],
        ),
        (
            "babeltowerShop.buy",
            vec![Value::Int(1001), Value::Int(1)],
            vec![Value::Int(1001), Value::Double(f64::from(u32::MAX))],
        ),
        (
            "babeltower.buyAtkNum",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
        (
            "copy_daily.buyAtkNum",
            vec![Value::Int(1), Value::Int(1)],
            vec![Value::Int(1), Value::Double(f64::from(u32::MAX))],
        ),
        (
            "dota.buyAtkNum",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
        (
            "purgatory.buyAtkNum",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
        (
            "awakeCopy.buyNum",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
        (
            "rebel.buyRebelAtkNum",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
        (
            "devilCopy.buyAttackTimes",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
        (
            "soaringCopy.buyAttackTimes",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
        (
            "arena.buyChallengeTimes",
            vec![Value::Int(1)],
            vec![Value::Double(f64::from(u32::MAX))],
        ),
    ] {
        assert_eq!(
            client.call_rpc(m, first_args, false).err,
            "ok",
            "{m} initial buy failed"
        );
        assert_ne!(
            client.call_rpc(m, overflow_args, false).err,
            "ok",
            "{m} must reject u32::MAX overflow"
        );
    }

    // CB-3: Arena daily limit (10 free + bought from above = 11)
    let mut my_pos = client
        .call_rpc("arena.enterArena", vec![], false)
        .ret
        .get_field("position")
        .and_then(Value::as_i64)
        .unwrap_or(16) as i32;
    for i in 0..11 {
        let target = if my_pos == 1 { 2 } else { my_pos - 1 };
        let resp = client.call_rpc(
            "arena.challenge",
            vec![Value::Int(my_pos), Value::Int(target)],
            false,
        );
        assert_eq!(resp.err, "ok", "arena challenge #{i} within quota failed");
        my_pos = resp
            .ret
            .get_field("position")
            .and_then(Value::as_i64)
            .unwrap_or(i64::from(my_pos)) as i32;
    }
    let over_target = if my_pos == 1 { 2 } else { my_pos - 1 };
    assert_eq!(
        client
            .call_rpc(
                "arena.challenge",
                vec![Value::Int(my_pos), Value::Int(over_target)],
                false
            )
            .err,
        "attack_limit_reached"
    );
    assert_eq!(
        client
            .call_rpc("arena.sweep", vec![Value::Int(over_target), Value::Int(1)], false)
            .err,
        "attack_limit_reached"
    );

    // CB-1: copy.pass, timeMachineCopy.pass, ecopy.pass reject stale pending_battles after exec/cap drain
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100_101), Value::empty_array()],
                false
            )
            .err,
        "ok"
    );
    // Clear 100102..=100106 so 200101 (Elite) unlocks too
    for st in [100_102, 100_103, 100_105, 100_106] {
        assert_eq!(
            client
                .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(st)], false)
                .err,
            "ok"
        );
        assert_eq!(
            client
                .call_rpc(
                    "copy.pass",
                    vec![Value::Int(1001), Value::Int(st), Value::empty_array()],
                    false
                )
                .err,
            "ok"
        );
    }
    // Start pending battle on 100102 (daily_cap = 10, currently 1/10), drain remaining 9 via sweep -> cap exhausted!
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_102)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.sweep",
                vec![Value::Int(1001), Value::Int(100_102), Value::Int(9)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100_102), Value::empty_array()],
                false
            )
            .err,
        "attack_limit_reached"
    );

    // Drain remaining execution (< 6) via sweep while keeping pending copy & timeMachineCopy battles
    assert_eq!(
        client
            .call_rpc("copy.attack", vec![Value::Int(1001), Value::Int(100_101)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("timeMachineCopy.attack", vec![Value::Int(1001), Value::Int(100_101)], false)
            .err,
        "ok"
    );
    loop {
        let cur_exec = client
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("execution")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if cur_exec < 6 {
            break;
        }
        assert_eq!(
            client
                .call_rpc(
                    "copy.sweep",
                    vec![Value::Int(1001), Value::Int(100_101), Value::Int(1)],
                    false
                )
                .err,
            "ok"
        );
    }
    assert_eq!(
        client
            .call_rpc(
                "copy.pass",
                vec![Value::Int(1001), Value::Int(100_101), Value::empty_array()],
                false
            )
            .err,
        "not_enough_execution"
    );
    assert_eq!(
        client
            .call_rpc(
                "timeMachineCopy.pass",
                vec![Value::Int(1001), Value::Int(100_101), Value::empty_array()],
                false
            )
            .err,
        "not_enough_execution"
    );

    // Restore execution via /heal, start pending ecopy.attack, drain execution < 12, then ecopy.pass fails
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/heal".into())], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("ecopy.attack", vec![Value::Int(2001), Value::Int(200_101)], false)
            .err,
        "ok"
    );
    loop {
        let cur_exec = client
            .call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("execution")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if cur_exec < 12 {
            break;
        }
        assert_eq!(
            client
                .call_rpc(
                    "copy.sweep",
                    vec![Value::Int(1001), Value::Int(100_101), Value::Int(1)],
                    false
                )
                .err,
            "ok"
        );
    }
    assert_eq!(
        client
            .call_rpc(
                "ecopy.pass",
                vec![Value::Int(2001), Value::Int(200_101), Value::empty_array()],
                false
            )
            .err,
        "not_enough_execution"
    );

    // =========================================================================
    // Iteration 2 Adversarial Hardening (`NEW-1`..`NEW-4` + `CB-8` assoc["1"])
    // =========================================================================
    assert_eq!(
        client
            .call_rpc("chat.sendWorld", vec![Value::Int(1), Value::String("/heal".into())], false)
            .err,
        "ok"
    );

    // NEW-1 (overflow guard): ExchangeShop offer 9 (item_qty=80, max_buy=u32::MAX) rejects u32::MAX
    let t_new1_ex = std::time::Instant::now();
    let new1_ex_resp = client.call_rpc(
        "shop.buy",
        vec![
            Value::Int(27),
            Value::String(String::new()),
            Value::Int(9),
            Value::Int(9),
            Value::Double(f64::from(u32::MAX)),
        ],
        false,
    );
    assert_eq!(new1_ex_resp.err, "exceed_buy_limit");
    assert!(
        t_new1_ex.elapsed() < std::time::Duration::from_millis(50),
        "NEW-1 exchange shop.buy u32::MAX took {:?}",
        t_new1_ex.elapsed()
    );

    // NEW-2: arena.sweep([target, 100]) records actual executed sweeps (5), NOT 100!
    assert_eq!(
        client.call_rpc("arena.buyChallengeTimes", vec![Value::Int(10)], false).err,
        "ok"
    );
    let dt_before = client
        .call_rpc("dailytask.getInfo", vec![], false)
        .ret
        .get_field("dailytask")
        .and_then(|d| d.get_field("3"))
        .and_then(|t| t.get_field("num"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let arena_sweep_target = if my_pos == 1 { 2 } else { 1 };
    let new2_sweep = client.call_rpc(
        "arena.sweep",
        vec![Value::Int(arena_sweep_target), Value::Int(100)],
        false,
    );
    assert_eq!(new2_sweep.err, "ok");
    let dt_after = client
        .call_rpc("dailytask.getInfo", vec![], false)
        .ret
        .get_field("dailytask")
        .and_then(|d| d.get_field("3"))
        .and_then(|t| t.get_field("num"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    assert_eq!(
        dt_after - dt_before,
        5,
        "NEW-2 arena.sweep([target, 100]) must advance dailytask['3']['num'] by 5, not 100"
    );

    // NEW-3: timeMachineCopy / ecopy / copy.sweep reject >= 2^32 and negative IDs cleanly
    let ov_1001 = Value::Double(((1u64 << 32) + 1001) as f64);
    let ov_100101 = Value::Double(((1u64 << 32) + 100_101) as f64);
    let ov_2001 = Value::Double(((1u64 << 32) + 2001) as f64);
    let ov_200101 = Value::Double(((1u64 << 32) + 200_101) as f64);
    for (m, args, expected) in [
        ("copy.getCopy", vec![ov_1001.clone()], "invalid_copy_stage"),
        ("timeMachineCopy.getCopy", vec![ov_1001.clone()], "invalid_copy_stage"),
        ("timeMachineCopy.attack", vec![ov_1001.clone(), Value::Int(100_101)], "invalid_copy_stage"),
        ("timeMachineCopy.attack", vec![Value::Int(1001), ov_100101.clone()], "invalid_copy_stage"),
        ("timeMachineCopy.pass", vec![ov_1001.clone(), Value::Int(100_101)], "invalid_copy_stage"),
        ("timeMachineCopy.pass", vec![Value::Int(1001), ov_100101.clone()], "invalid_copy_stage"),
        ("copy.sweep", vec![ov_1001.clone(), Value::Int(100_101), Value::Int(1)], "invalid_copy_stage"),
        ("timeMachineCopy.sweep", vec![ov_1001, Value::Int(100_101), Value::Int(1)], "invalid_copy_stage"),
        ("ecopy.attack", vec![ov_2001.clone(), Value::Int(200_101)], "invalid_elite_chapter"),
        ("ecopy.attack", vec![Value::Int(2001), ov_200101.clone()], "invalid_copy_stage"),
        ("ecopy.pass", vec![ov_2001.clone(), Value::Int(200_101)], "invalid_elite_chapter"),
        ("ecopy.pass", vec![Value::Int(2001), ov_200101.clone()], "invalid_copy_stage"),
        ("ecopy.sweep", vec![ov_2001, Value::Int(200_101), Value::Int(1)], "invalid_elite_chapter"),
        ("ecopy.sweep", vec![Value::Int(2001), ov_200101, Value::Int(1)], "invalid_copy_stage"),
    ] {
        assert_eq!(
            client.call_rpc(m, args, false).err,
            expected,
            "NEW-3 {m} failed to reject >= 2^32 ID"
        );
    }

    // NEW-4: SecondaryRaffleHub & event_pay_rpcs reject negative/0/invalid/>=2^32 quantities
    let gold_before_new4 = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    for bad in &bad_inputs {
        for (m, expected) in [
            ("heroLegendRaffle.buyToken", "invalid_buy_num"),
            ("tmHeroLegendRaffle.buyToken", "invalid_buy_num"),
            ("heroLegendRaffle.raffle", "invalid_raffle_num"),
            ("tmHeroLegendRaffle.raffle", "invalid_raffle_num"),
            ("raffleArm.raffle", "invalid_arm_raffle_num"),
            ("tmRaffleArm.raffle", "invalid_arm_raffle_num"),
            ("activity8Years.luckyBuyTicket", "invalid_buy_num"),
        ] {
            assert_eq!(
                client.call_rpc(m, vec![bad.clone()], false).err,
                expected,
                "NEW-4 {m} failed on {bad:?}"
            );
        }
        assert_eq!(
            client
                .call_rpc("activityActiveTaskShop.exchange", vec![Value::Int(1), bad.clone()], false)
                .err,
            "invalid_buy_num",
            "NEW-4 activityActiveTaskShop.exchange failed on {bad:?}"
        );
    }
    let gold_after_new4 = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(gold_after_new4, gold_before_new4);

    // CB-8 note: bag.sellItems with Amf3Array(dense=[[gid, 1]], assoc={"1": [0, 1]}) must reject!
    let mixed_assoc1 = client.call_rpc(
        "bag.sellItems",
        vec![Value::Array {
            dense: vec![Value::dense_array(vec![
                Value::Int(gid_16012),
                Value::Int(1),
            ])],
            assoc: vec![(
                "1".to_string(),
                Value::dense_array(vec![Value::Int(0), Value::Int(1)]),
            )],
        }],
        false,
    );
    assert_eq!(mixed_assoc1.err, "invalid_sell_entry");

    drop(client);
    server.shutdown();
}

#[test]
fn m4_t5_tier5_iter3_rem1_to_rem4_strict_all() {
    let dir = TempDirGuard::new("m4_t5_iter3_rem1_to_rem4");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start strict_all server");

    let dev = "m4t5_iter3_dev";
    let ticket = strict_auth_guest(server.http_addr, dev);
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter3Tester".into())],
                false
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );

    for gm in ["/level 100", "/gold 50000000", "/vip 10"] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(gm.into())],
                    false
                )
                .err,
            "ok"
        );
    }

    let get_gold = |c: &mut StrictWireClient| -> i64 {
        c.call_rpc("user.getUser", vec![], false)
            .ret
            .get_field("gold")
            .and_then(Value::as_i64)
            .unwrap()
    };

    // REM-1: shop.buy([8, "", 10, 10, 200]) fails with bag_full without deducting gold,
    // and gold remains preserved across a subsequent valid RPC.
    assert_eq!(client.call_rpc("shop.getInfo", vec![Value::Int(8)], false).err, "ok");
    let gold_rem1 = get_gold(&mut client);
    let bag_full_resp = client.call_rpc(
        "shop.buy",
        vec![
            Value::Int(8),
            Value::String(String::new()),
            Value::Int(10),
            Value::Int(10),
            Value::Int(200),
        ],
        false,
    );
    assert_eq!(bag_full_resp.err, "bag_full");
    assert_eq!(get_gold(&mut client), gold_rem1, "gold must not drop on bag_full");
    let valid_buy = client.call_rpc(
        "shop.buy",
        vec![
            Value::Int(8),
            Value::String(String::new()),
            Value::Int(18),
            Value::Int(18),
            Value::Int(1),
        ],
        false,
    );
    assert_eq!(valid_buy.err, "ok");
    assert_eq!(get_gold(&mut client), gold_rem1 - 10);

    // REM-2: copy.resetAtkNum, timeMachineCopy.resetAtkNum, ecopy.reset, fetchPrize, fetchBoxReward, fail
    let gold_rem2 = get_gold(&mut client);
    let ov_1001 = Value::Double(((1u64 << 32) + 1001) as f64);
    let ov_200101 = Value::Double(((1u64 << 32) + 200_101) as f64);
    for (m, args, expected) in [
        ("copy.resetAtkNum", vec![Value::Int(0), Value::Int(0)], "invalid_copy_stage"),
        ("copy.resetAtkNum", vec![Value::Int(1001), Value::Int(0)], "invalid_copy_stage"),
        ("copy.resetAtkNum", vec![Value::Int(1001), Value::Int(-1)], "invalid_copy_stage"),
        ("timeMachineCopy.resetAtkNum", vec![Value::Int(1001), Value::Int(0)], "invalid_copy_stage"),
        ("timeMachineCopy.resetAtkNum", vec![ov_1001.clone(), Value::Int(100_101)], "invalid_copy_stage"),
        ("ecopy.reset", vec![Value::Int(2001), Value::Int(0)], "invalid_copy_stage"),
        ("ecopy.reset", vec![Value::Int(2001), ov_200101], "invalid_copy_stage"),
        ("copy.fetchPrize", vec![Value::Int(0), Value::Int(1)], "invalid_copy_stage"),
        ("copy.fetchBoxReward", vec![Value::Int(1001), Value::Int(0)], "invalid_copy_stage"),
        ("copy.fail", vec![Value::Int(1001), Value::Int(0)], "invalid_copy_stage"),
    ] {
        let resp = client.call_rpc(m, args, false);
        assert_eq!(resp.err, expected, "REM-2 {m} unexpected err");
    }
    assert_eq!(get_gold(&mut client), gold_rem2);

    // REM-3: arena.challenge rejects invalid/zero/negative/overflow target positions
    assert_eq!(client.call_rpc("arena.getArenaInfo", vec![], false).err, "ok");
    let bad_inputs = [
        Value::Int(0),
        Value::Int(-1),
        Value::String("abc".into()),
        Value::Double((1u64 << 32) as f64),
        Value::Double(((1u64 << 32) + 2) as f64),
    ];
    for bad in &bad_inputs {
        let r1 = client.call_rpc("arena.challenge", vec![bad.clone()], false);
        assert_eq!(r1.err, "opponents_err", "REM-3 1-arg arena.challenge on {bad:?}");
        let r2 = client.call_rpc("arena.challenge", vec![Value::Int(0), bad.clone()], false);
        assert_eq!(r2.err, "opponents_err", "REM-3 2-arg arena.challenge on {bad:?}");
    }

    // REM-4: activityActiveTaskShop.{exchange,buy}, babeltowerShop.buy, and audited siblings reject bad inputs
    let gold_rem4 = get_gold(&mut client);
    for bad in &bad_inputs {
        assert_eq!(
            client
                .call_rpc("activityActiveTaskShop.exchange", vec![bad.clone(), Value::Int(1)], false)
                .err,
            "invalid_ware_id"
        );
        assert_eq!(
            client
                .call_rpc("activityActiveTaskShop.buy", vec![bad.clone()], false)
                .err,
            "invalid_gift_id"
        );
        assert_eq!(
            client
                .call_rpc("babeltowerShop.buy", vec![bad.clone(), Value::Int(1)], false)
                .err,
            "invalid_goods_id"
        );
        assert_eq!(
            client
                .call_rpc("babeltowerShop.buy", vec![Value::Int(1001), bad.clone()], false)
                .err,
            "invalid_buy_num"
        );
        for (m, expected) in [
            ("dailyDiscount.receive", "invalid_daily_id"),
            ("firstGift.receiveReward", "invalid_first_gift_tier"),
            ("sign.gainAccSignReward", "invalid_sign_days"),
            ("superSign.sign", "invalid_day"),
            ("weekGift.buy", "invalid_gift_id"),
            ("activityBattlePass.recvReward", "invalid_reward_id"),
            ("evaluate.praise", "invalid_eval_id"),
            ("dress.wear", "invalid_dress_id"),
            ("exchange.exchangeAwake", "invalid_awake_id"),
        ] {
            assert_eq!(
                client.call_rpc(m, vec![bad.clone()], false).err,
                expected,
                "REM-4 sibling {m} failed on {bad:?}"
            );
        }
    }
    assert_eq!(get_gold(&mut client), gold_rem4);

    drop(client);
    server.shutdown();
}

#[test]
fn m4_t5_tier5_iter4_rem5_copy_daily_bag_full_atomicity_strict_all() {
    let dir = TempDirGuard::new("m4_t5_iter4_rem5_copy_daily");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start strict_all server");

    let dev = "m4t5_iter4_rem5_dev";
    let ticket = strict_auth_guest(server.http_addr, dev);
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter4Rem5Tester".into())],
                false
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    for gm in ["/level 100", "/gold 50000000", "/vip 10"] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(gm.into())],
                    false
                )
                .err,
            "ok"
        );
    }

    // Fill Treasure sub-bag (`treas`) to 200/200 via `shop.buy([8, "", 10, 10, needed])`
    assert_eq!(
        client
            .call_rpc("shop.getInfo", vec![Value::Int(8)], false)
            .err,
        "ok"
    );
    let bag0 = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let cur_treas = match bag0.get_field("treas") {
        Some(Value::Object(m)) => m.dynamic_members.len() as i32,
        _ => 0,
    };
    let treas_cap = bag0
        .get_field("gridMaxNum")
        .and_then(|gm| gm.get_field("treas"))
        .and_then(Value::as_i64)
        .unwrap_or(200) as i32;
    let needed = (treas_cap - cur_treas).max(1);
    assert_eq!(
        client
            .call_rpc(
                "shop.buy",
                vec![
                    Value::Int(8),
                    Value::String(String::new()),
                    Value::Int(10),
                    Value::Int(10),
                    Value::Int(needed),
                ],
                false
            )
            .err,
        "ok"
    );

    // Confirm `copy_daily.getInfo([3])` starts at last_num == 2, pass == []
    let info0 = client
        .call_rpc("copy_daily.getInfo", vec![Value::Int(3)], false)
        .ret;
    assert_eq!(info0.get_field("last_num").and_then(Value::as_i64), Some(2));
    assert_eq!(
        match info0.get_field("pass") {
            Some(Value::Array { dense, .. }) => Some(dense.len()),
            _ => None,
        },
        Some(0)
    );

    // Path A1: first-clear `copy_daily.pass([3, 301, []])` on full treas -> `bag_full` without mutating pass/last_num
    assert_eq!(
        client
            .call_rpc(
                "copy_daily.attack",
                vec![Value::Int(3), Value::Int(301)],
                false
            )
            .err,
        "ok"
    );
    for attempt in 0..3 {
        let resp = client.call_rpc(
            "copy_daily.pass",
            vec![Value::Int(3), Value::Int(301), Value::empty_array()],
            false,
        );
        assert_eq!(resp.err, "bag_full", "pass attempt {attempt} must fail bag_full");
        let info_after = client
            .call_rpc("copy_daily.getInfo", vec![Value::Int(3)], false)
            .ret;
        assert_eq!(
            info_after.get_field("last_num").and_then(Value::as_i64),
            Some(2),
            "last_num must remain 2 after bag_full"
        );
        assert_eq!(
            match info_after.get_field("pass") {
                Some(Value::Array { dense, .. }) => Some(dense.len()),
                _ => None,
            },
            Some(0),
            "pass must remain empty after bag_full"
        );
    }

    // Free 1 treasure slot -> first-clear `pass` succeeds cleanly
    let bag_full = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let sell_gid1 = match bag_full.get_field("treas") {
        Some(Value::Object(m)) => m
            .iter()
            .next()
            .and_then(|(k, _)| k.parse::<i32>().ok())
            .expect("treas gid"),
        other => panic!("expected treas map, got {other:?}"),
    };
    assert_eq!(
        client
            .call_rpc(
                "bag.sellItems",
                vec![Value::dense_array(vec![Value::dense_array(vec![
                    Value::Int(sell_gid1),
                    Value::Int(1),
                ])])],
                false
            )
            .err,
        "ok"
    );
    let pass_ok = client.call_rpc(
        "copy_daily.pass",
        vec![Value::Int(3), Value::Int(301), Value::empty_array()],
        false,
    );
    assert_eq!(pass_ok.err, "ok");
    assert_eq!(pass_ok.ret.get_field("last_num").and_then(Value::as_i64), Some(2));

    // `copy_daily.pass([3, 301])` granted 1x 181_001 treasure, so `treas` is back at 200/200;
    // verify replay `pass` and `sweep` preserve `last_num == 2` on `bag_full`
    assert_eq!(
        client
            .call_rpc(
                "copy_daily.attack",
                vec![Value::Int(3), Value::Int(301)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "copy_daily.pass",
                vec![Value::Int(3), Value::Int(301), Value::empty_array()],
                false,
            )
            .err,
        "bag_full"
    );
    for _ in 0..2 {
        assert_eq!(
            client
                .call_rpc(
                    "copy_daily.sweep",
                    vec![Value::Int(3), Value::Int(301)],
                    false
                )
                .err,
            "bag_full"
        );
    }
    let info_mid = client
        .call_rpc("copy_daily.getInfo", vec![Value::Int(3)], false)
        .ret;
    assert_eq!(info_mid.get_field("last_num").and_then(Value::as_i64), Some(2));

    // Free 1 slot -> `copy_daily.sweep([3, 301])` succeeds with `last_num == 1`
    let bag_full2 = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let sell_gid2 = match bag_full2.get_field("treas") {
        Some(Value::Object(m)) => m
            .iter()
            .next()
            .and_then(|(k, _)| k.parse::<i32>().ok())
            .expect("treas gid"),
        other => panic!("expected treas map, got {other:?}"),
    };
    assert_eq!(
        client
            .call_rpc(
                "bag.sellItems",
                vec![Value::dense_array(vec![Value::dense_array(vec![
                    Value::Int(sell_gid2),
                    Value::Int(1),
                ])])],
                false
            )
            .err,
        "ok"
    );
    let sweep_ok = client.call_rpc(
        "copy_daily.sweep",
        vec![Value::Int(3), Value::Int(301)],
        false,
    );
    assert_eq!(sweep_ok.err, "ok");
    assert_eq!(
        sweep_ok.ret.get_field("last_num").and_then(Value::as_i64),
        Some(1)
    );

    drop(client);
    server.shutdown();
}

#[test]
fn m4_t5_tier5_iter5_rem6_and_truncation_hardening_strict_all() {
    let dir = TempDirGuard::new("m4_t5_iter5_rem6");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start strict_all server");

    let dev = "m4t5_iter5_rem6_dev";
    let ticket = strict_auth_guest(server.http_addr, dev);
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter5Rem6Tester".into())],
                false
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    for gm in [
        "/level 100",
        "/copper 50000000",
        "/item 50105 100",
        "/item 3113001 40",
        "/item 3220011 5",
        "/item 3220012 5",
        "/item 3220013 5",
    ] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(gm.into())],
                    false
                )
                .err,
            "ok"
        );
    }

    let heroes_before = match client.call_rpc("hero.getAllHeroes", vec![], false).ret {
        Value::Object(m) => m.dynamic_members.len(),
        other => panic!("expected hero map, got {other:?}"),
    };
    let bag_before = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let frag_50105_before = sum_bag_template_count(&bag_before, "heroFrag", 50_105);
    let frag_3113001_before = sum_bag_template_count(&bag_before, "armFrag", 3_113_001);
    assert!(frag_50105_before >= 100);
    assert!(frag_3113001_before >= 40);

    // [REM-6] `>= 2^32` unmatched IDs must reject cleanly instead of truncating `as u32`
    let trunc_hero = Value::Double(((1i64 << 32) + 50_105) as f64);
    let trunc_arm = Value::Double(((1i64 << 32) + 3_113_001) as f64);
    let trunc_treas = Value::Double(((1i64 << 32) + 182_001) as f64);

    assert_eq!(
        client
            .call_rpc("exchange.composeHero", vec![trunc_hero, Value::Int(1)], false)
            .err,
        "invalid_fragment_id"
    );
    assert_eq!(
        client
            .call_rpc("exchange.composeArm", vec![trunc_arm.clone(), Value::Int(1)], false)
            .err,
        "invalid_fragment_id"
    );
    assert_eq!(
        client
            .call_rpc(
                "exchange.composeTreasureByFragment",
                vec![trunc_arm, Value::Int(1)],
                false
            )
            .err,
        "invalid_fragment_id"
    );
    assert_eq!(
        client
            .call_rpc(
                "exchange.oneKeycomposeTreasure",
                vec![trunc_treas.clone()],
                false
            )
            .err,
        "invalid_treasure_id"
    );
    assert_eq!(
        client
            .call_rpc("exchange.oneKeyComposeTreasure", vec![trunc_treas], false)
            .err,
        "invalid_treasure_id"
    );
    assert_eq!(
        client
            .call_rpc(
                "spirit.transferSpirit",
                vec![Value::Int(1), Value::Int(2), Value::Int(257), Value::Int(258)],
                false
            )
            .err,
        "invalid_spirit_args"
    );

    // Verify no heroes were crafted and no fragments were consumed by rejected calls
    let heroes_after_rej = match client.call_rpc("hero.getAllHeroes", vec![], false).ret {
        Value::Object(m) => m.dynamic_members.len(),
        other => panic!("expected hero map, got {other:?}"),
    };
    assert_eq!(heroes_after_rej, heroes_before);
    let bag_after_rej = client.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(
        sum_bag_template_count(&bag_after_rej, "heroFrag", 50_105),
        frag_50105_before
    );
    assert_eq!(
        sum_bag_template_count(&bag_after_rej, "armFrag", 3_113_001),
        frag_3113001_before
    );

    // Verify valid IDs AND valid `item_id` lookup from `bag.bagInfo` still succeed
    let hero_item_id = match bag_after_rej.get_field("heroFrag") {
        Some(Value::Object(m)) => m
            .iter()
            .find_map(|(_, v)| {
                (v.get_field("item_template_id").and_then(Value::as_i64) == Some(50_105))
                    .then(|| v.get_field("item_id").and_then(Value::as_i64))
                    .flatten()
            })
            .expect("50105 item_id"),
        other => panic!("expected heroFrag map, got {other:?}"),
    };
    assert_eq!(
        client
            .call_rpc(
                "exchange.composeHero",
                vec![Value::Double(hero_item_id as f64), Value::Int(1)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "exchange.composeArm",
                vec![Value::Int(3_113_001), Value::Int(1)],
                false
            )
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "exchange.oneKeycomposeTreasure",
                vec![Value::Int(182_001)],
                false
            )
            .err,
        "ok"
    );

    drop(client);
    server.shutdown();
}

#[test]
fn m4_t5_tier5_iter6_rem7_rem8_top_animal_and_raffle_strict_all() {
    let dir = TempDirGuard::new("m4_t5_iter6_rem7_rem8");
    let cfg = DaemonConfig::strict_all(dir.path.clone());
    let server = RunningServer::start(cfg).expect("start strict_all server");

    let dev = "m4t5_iter6_rem7_rem8_dev";
    let ticket = strict_auth_guest(server.http_addr, dev);
    let mut client = StrictWireClient::connect(server.tcp_addr);
    assert_eq!(
        client
            .call_rpc("user.login", vec![ticket.login_map()], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc(
                "user.createUser",
                vec![Value::Int(1), Value::String("Iter6Rem78QA".into())],
                false
            )
            .err,
        "ok"
    );
    let uid = client
        .call_rpc("user.getUserBeforLogin", vec![], false)
        .ret
        .get_field("uid")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(
        client
            .call_rpc("user.userLogin", vec![Value::Int(uid as i32)], false)
            .ret
            .as_str(),
        Some("ok")
    );
    for gm in [
        "/level 100",
        "/gold 50000",
        "/item 50105 100",
        "/item 101001 1",
        "/item 5400001 1",
    ] {
        assert_eq!(
            client
                .call_rpc(
                    "chat.sendWorld",
                    vec![Value::Int(1), Value::String(gm.into())],
                    false
                )
                .err,
            "ok"
        );
    }

    // [REM-7] Non-TopAnimal items (stackable hero fragment 50105 & arm 101001) must be rejected
    // by `formation.addTopAnimal` & `topanimal.addTopAnimal` without duplicating stacks!
    let bag_before = client.call_rpc("bag.bagInfo", vec![], false).ret;
    let frag_before = sum_bag_template_count(&bag_before, "heroFrag", 50_105);
    assert_eq!(frag_before, 100);
    let (frag_gid, _) = find_bag_entry_by_tid(&bag_before, "heroFrag", 50_105).expect("50105");
    let (arm_gid, _) = find_bag_entry_by_tid(&bag_before, "arm", 101_001).expect("101001");
    let (ta_gid, _) = find_bag_entry_by_tid(&bag_before, "top_animal", 5_400_001).expect("5400001");

    for (method, bad_gid) in [
        ("formation.addTopAnimal", frag_gid),
        ("topanimal.addTopAnimal", frag_gid),
        ("formation.addTopAnimal", arm_gid),
        ("topanimal.addTopAnimal", arm_gid),
    ] {
        assert_eq!(
            client
                .call_rpc(
                    method,
                    vec![Value::Int(1), Value::Int(bad_gid)],
                    false
                )
                .err,
            "equip_type_mismatch",
            "{method} must reject non-TopAnimal gid={bad_gid}"
        );
    }
    let bag_after_rej = client.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(
        sum_bag_template_count(&bag_after_rej, "heroFrag", 50_105),
        frag_before
    );
    assert_eq!(
        sum_bag_template_count(&bag_after_rej, "arm", 101_001),
        1
    );

    // Valid TopAnimal equip/unequip must preserve exact count
    assert_eq!(
        client
            .call_rpc(
                "formation.addTopAnimal",
                vec![Value::Int(1), Value::Int(ta_gid)],
                false
            )
            .err,
        "ok"
    );
    let bag_while_eq = client.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(
        sum_bag_template_count(&bag_while_eq, "top_animal", 5_400_001),
        0
    );
    assert_eq!(
        client
            .call_rpc("formation.removeTopAnimal", vec![Value::Int(1)], false)
            .err,
        "ok"
    );
    let bag_after_unequip = client.call_rpc("bag.bagInfo", vec![], false).ret;
    assert_eq!(
        sum_bag_template_count(&bag_after_unequip, "top_animal", 5_400_001),
        1
    );

    // [REM-8] `raffle.raffleHot` and `raffle.raffleRed` must reject invalid 2nd-arg counts
    // (-5, 999999, 0, "abc", 1.5, 2^32 + 10) without deducting Gold!
    assert_eq!(
        client
            .call_rpc("raffle.raffleHot", vec![Value::Int(0)], false)
            .err,
        "ok"
    );
    assert_eq!(
        client
            .call_rpc("raffle.raffleRed", vec![Value::Int(0)], false)
            .err,
        "ok"
    );
    let gold_before = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold_num")
        .and_then(Value::as_i64)
        .unwrap();

    let bad_counts = [
        Value::Int(-5),
        Value::Int(999_999),
        Value::Int(0),
        Value::String("abc".into()),
        Value::Double(1.5),
        Value::Double(((1i64 << 32) + 10) as f64),
    ];
    for method in ["raffle.raffleHot", "raffle.raffleRed", "raffle.multiRaffleHot"] {
        for bad in &bad_counts {
            assert_eq!(
                client
                    .call_rpc(method, vec![Value::Int(0), bad.clone()], false)
                    .err,
                "invalid_raffle_num",
                "{method} must reject bad count {bad:?}"
            );
        }
    }
    let gold_after = client
        .call_rpc("user.getUser", vec![], false)
        .ret
        .get_field("gold_num")
        .and_then(Value::as_i64)
        .unwrap();
    assert_eq!(gold_after, gold_before);

    drop(client);
    server.shutdown();
}
