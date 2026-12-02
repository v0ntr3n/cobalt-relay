//! Thread-safe `ServerWorld` coordinating `MapiService` (HTTP SDK), `PlayerStore` (WAL + atomic JSON),
//! `GameplayEngine` (towns, chat/GM, gacha, shop, mail/rewards, PvE copy, arena), and live TCP peer pushes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use gserver_data::{
    protagonist_by_utid, GameDataStore, FUNCTION_NODE_RULES, TM_FUNCTION_NODE_RULES,
};
use gserver_gameplay::engine::GameplayEngine;
use gserver_gameplay::mail::RewardEntry;
use gserver_gameplay::town::TownRoomManager;
use gserver_http::{AccountPersistence, MapiService, PersistedAccount, RoleSummary};
use gserver_player::{
    is_valid_battle_grid_cell, Account, JsonValue as PlayerJson, PlayerProfile, PlayerStore,
};
use gserver_protocol::{encode_s2c_single_frame, S2cEnvelope, ServerTxEncoder, Value};
use gserver_rpc_catalog::bootstrap::{
    build_random_names_ret, BarrageState, EnterViewSnapshot, VaConfig,
};

use crate::bridge::{
    catalog_amf3_to_protocol, dto_to_amf3, dto_to_player_json, export_gameplay_engines_to_profile,
    export_raffle_state_to_profile, import_gameplay_engines_from_profile_with_options,
    import_raffle_state_from_profile, player_json_to_amf3, player_json_to_dto,
    profile_to_gameplay_state_with_store, sync_gameplay_back_to_profile, to_gameplay_request,
    u64_to_amf3,
};
use crate::bxh_snapshot::{build_self_rank_entry, BxhSnapshot};
use crate::config::DaemonConfig;
use crate::player_rpcs::{normalize_player_method, try_handle_player_rpc};

/// Per-TCP-connection session state tracked across RPCs.
#[derive(Debug, Default, Clone)]
pub struct ConnectionSession {
    pub authenticated_pid: Option<String>,
    pub qid: String,
    pub group_id: String,
    pub logged_in_uid: Option<u64>,
    pub session_token: String,
    pub is_tm: bool,
    pub is_royal_city: bool,
    pub is_secondary_channel: bool,
}

#[derive(Debug, Clone)]
struct SecondaryGatewayGrant {
    uid: u64,
    pid: String,
    is_super_map: bool,
    token: String,
    expires_at: u64,
}

#[derive(Debug, Clone)]
struct HeroEvalEntry {
    eid: u32,
    sender_uid: u64,
    sender_uname: String,
    sender_utid: u32,
    message: String,
    praise: u32,
    negative: u32,
    praised_uids: BTreeSet<u64>,
}

/// Output envelopes produced by handling one client `RpcRequest`.
pub struct HandledRpc {
    /// Envelopes to send back to the calling TCP connection (response first, followed by caller pushes).
    pub caller_envelopes: Vec<S2cEnvelope>,
    /// Asynchronous `(target_uid, S2cEnvelope)` pushes to deliver to other connected peers.
    pub peer_envelopes: Vec<(u64, S2cEnvelope)>,
}

struct WorldInner {
    store: PlayerStore,
    gameplay: GameplayEngine,
    peers: HashMap<u64, Vec<Arc<Mutex<TcpStream>>>>,
    token_seq: u64,
    evaluates: BTreeMap<u32, Vec<HeroEvalEntry>>,
    eval_seq: u32,
    secondary_grants: Vec<SecondaryGatewayGrant>,
}

struct WorldMapiPersistence(Weak<ServerWorld>);

fn persisted_to_player_account(acct: &PersistedAccount, now_ts: u64) -> Account {
    Account {
        pid: acct.pid.clone(),
        qid: acct.user_id.clone(),
        username: acct.username.clone(),
        auth_token: acct.auth_token.clone(),
        characters: BTreeMap::new(),
        created_at: u64::try_from(acct.created_at).unwrap_or(now_ts),
        last_login_at: u64::try_from(acct.last_login_time).unwrap_or(now_ts),
        banned_until: 0,
        ban_reason: None,
        password_salt: acct.password_salt.clone(),
        password_hash: acct.password_hash.clone(),
        is_guest: Some(acct.is_guest),
        device_id: acct.device_id.clone(),
        reg_plosgn: Some(acct.reg_plosgn),
        login_count: Some(acct.login_count),
    }
}

impl AccountPersistence for WorldMapiPersistence {
    fn on_account_created(&self, acct: &PersistedAccount) -> Result<(), String> {
        let Some(world) = self.0.upgrade() else {
            return Ok(());
        };
        let now_ts = ServerWorld::now_unix_secs();
        let player_acc = persisted_to_player_account(acct, now_ts);
        let mut guard = world
            .inner
            .lock()
            .map_err(|_| "world lock poisoned".to_string())?;
        guard
            .store
            .upsert_account_from_mapi(player_acc, now_ts)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn on_account_login(&self, acct: &PersistedAccount) -> Result<(), String> {
        let Some(world) = self.0.upgrade() else {
            return Ok(());
        };
        let now_ts = ServerWorld::now_unix_secs();
        let player_acc = persisted_to_player_account(acct, now_ts);
        let mut guard = world
            .inner
            .lock()
            .map_err(|_| "world lock poisoned".to_string())?;
        guard
            .store
            .upsert_account_from_mapi(player_acc, now_ts)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn account_exists_by_pid_or_username(&self, pid: &str, username: &str) -> bool {
        let Some(world) = self.0.upgrade() else {
            return false;
        };
        let Ok(guard) = world.inner.lock() else {
            return false;
        };
        guard.store.get_account(pid).is_some()
            || guard.store.find_account_by_username_ci(username).is_some()
    }
}

/// Shared dual-protocol server state bridged across the HTTP MAPI listener and TCP Game Server.
pub struct ServerWorld {
    config: DaemonConfig,
    mapi: Arc<MapiService>,
    data_store: GameDataStore,
    bxh_snapshot: BxhSnapshot,
    tx_encoder: ServerTxEncoder,
    bound_tcp_port: AtomicU16,
    inner: Mutex<WorldInner>,
}

impl ServerWorld {
    pub fn open(config: DaemonConfig, mapi: Arc<MapiService>) -> Result<Arc<Self>, String> {
        let store = PlayerStore::open(&config.data_dir, config.starter.clone())
            .map_err(|e| format!("failed to open PlayerStore at {:?}: {e}", config.data_dir))?;

        let data_store = if let Some(ref export_dir) = config.db_export_dir {
            GameDataStore::from_export_dir(export_dir)
                .map_err(|e| format!("failed to load exported DB dir {:?}: {e}", export_dir))?
        } else {
            GameDataStore::new_embedded()
        };

        let bxh_snapshot = if let Some(ref snap_path) = config.bxh_snapshot_path {
            BxhSnapshot::load_optional(snap_path).unwrap_or_else(|e| {
                eprintln!("[gserver] warning: ignoring BXH snapshot {:?}: {e}", snap_path);
                BxhSnapshot::default()
            })
        } else {
            BxhSnapshot::default()
        };

        let mut gameplay = GameplayEngine::new(0x4F4D_4733_515F_564E);
        let snap_arena = bxh_snapshot.extract_arena_players();
        if !snap_arena.is_empty() {
            gameplay.arena.seed_competitors_with_htid(
                snap_arena
                    .into_iter()
                    .map(|p| (p.uid, p.uname, p.level, p.fight_force, p.position, p.htid))
                    .collect(),
            );
        }

        // Hydrate MapiService role summaries & GameplayEngine from persisted PlayerStore!
        let import_cg_from_profiles = store.cross_guild_state().is_none();
        let mut roles_by_pid: HashMap<String, Vec<RoleSummary>> = HashMap::new();
        for profile in Self::collect_all_persisted_profiles(&store) {
            gp_register_and_role(
                &profile,
                &data_store,
                &mut gameplay,
                &mut roles_by_pid,
                import_cg_from_profiles,
            );
        }
        if let Some(cg_json) = store.cross_guild_state() {
            gameplay
                .cross_guild
                .import_world_state(&player_json_to_dto(cg_json));
        }
        gameplay.cross_guild.sync_players(&mut gameplay.players);
        for (pid, roles) in roles_by_pid {
            mapi.set_roles_for_pid(pid, roles);
        }
        // Hydrate persisted MAPI credentials, guest device bindings, and pid/username uniqueness.
        for acc in store.accounts().values() {
            mapi.hydrate_account(PersistedAccount {
                user_id: acc.qid.clone(),
                pid: acc.pid.clone(),
                username: acc.username.clone(),
                password_salt: acc.password_salt.clone(),
                password_hash: acc.password_hash.clone(),
                is_guest: acc.is_guest.unwrap_or(false),
                device_id: acc.device_id.clone(),
                auth_token: acc.auth_token.clone(),
                created_at: acc.created_at as i64,
                last_login_time: acc.last_login_at as i64,
                login_count: acc.login_count.unwrap_or(1),
                reg_plosgn: acc.reg_plosgn.unwrap_or(2),
            });
        }

        let world = Arc::new(Self {
            config,
            mapi: Arc::clone(&mapi),
            data_store,
            bxh_snapshot,
            tx_encoder: ServerTxEncoder::new(),
            bound_tcp_port: AtomicU16::new(9001),
            inner: Mutex::new(WorldInner {
                store,
                gameplay,
                peers: HashMap::new(),
                token_seq: 1000,
                evaluates: BTreeMap::new(),
                eval_seq: 0,
                secondary_grants: Vec::new(),
            }),
        });
        mapi.set_persistence(Arc::new(WorldMapiPersistence(Arc::downgrade(&world))));
        Ok(world)
    }

    fn collect_all_persisted_profiles(store: &PlayerStore) -> Vec<PlayerProfile> {
        let mut out = Vec::new();
        let players_dir = store.data_dir().join("players");
        if let Ok(entries) = std::fs::read_dir(players_dir) {
            for entry in entries.flatten() {
                if let Some(stem) = entry.path().file_stem().and_then(|s| s.to_str()) {
                    if let Ok(uid) = stem.parse::<u64>() {
                        if let Some(p) = store.get_player(uid) {
                            out.push(p.clone());
                        }
                    }
                }
            }
        }
        out
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    pub fn mapi(&self) -> &Arc<MapiService> {
        &self.mapi
    }

    pub fn data_store(&self) -> &GameDataStore {
        &self.data_store
    }

    pub fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1_795_500_500)
    }

    pub fn online_player_count(&self) -> usize {
        self.inner.lock().map(|g| g.peers.len()).unwrap_or(0)
    }

    /// Records the actual bound TCP port on both `ServerWorld` and `GameplayEngine` so
    /// `imperialcity.getImperialCityHost` / `getEnterInfo` never return stale hardcoded `9001`.
    pub fn set_tcp_port(&self, port: u16) {
        if port > 0 {
            self.bound_tcp_port.store(port, Ordering::Relaxed);
            if let Ok(mut guard) = self.inner.lock() {
                guard.gameplay.set_bound_tcp_port(port);
            }
        }
    }

    pub fn tcp_port(&self) -> u16 {
        self.bound_tcp_port.load(Ordering::Relaxed)
    }

    /// Registers a live TCP writer for `uid` (preserving dual sockets e.g. Main + RoyalCity).
    pub fn bind_peer_stream(&self, uid: u64, writer: Arc<Mutex<TcpStream>>) {
        if let Ok(mut guard) = self.inner.lock() {
            let list = guard.peers.entry(uid).or_default();
            if !list.iter().any(|existing| Arc::ptr_eq(existing, &writer)) {
                list.push(writer);
            }
        }
    }

    /// Removes only the disconnected writer from `peers`, leaving other active sockets (such as
    /// the main socket when a `RoyalCity` secondary socket closes) connected cleanly.
    pub fn on_disconnect(
        &self,
        session: &ConnectionSession,
        writer: &Arc<Mutex<TcpStream>>,
    ) {
        let Some(uid) = session.logged_in_uid else {
            return;
        };
        let now_ts = Self::now_unix_secs();
        let deliveries: Vec<(Arc<Mutex<TcpStream>>, S2cEnvelope)> = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let mut removed = false;
            let mut remaining = 0usize;
            if let Some(list) = guard.peers.get_mut(&uid) {
                let before = list.len();
                list.retain(|cur| !Arc::ptr_eq(cur, writer));
                removed = list.len() != before;
                remaining = list.len();
                if list.is_empty() {
                    guard.peers.remove(&uid);
                }
            }
            if !removed {
                return;
            }
            let should_leave_town = remaining == 0
                || (session.is_royal_city && guard.gameplay.town.is_in_royal_city(uid));
            if !should_leave_town {
                return;
            }
            let (_, bcasts) = guard.gameplay.town.leave_town(uid, now_ts);
            let mut out = Vec::new();
            for (target_uid, pkt) in bcasts {
                if let Some(streams) = guard.peers.get(&target_uid) {
                    let env = S2cEnvelope::push(pkt.callback_name, dto_to_amf3(&pkt.ret, true))
                        .with_time(pkt.time as i64);
                    for s in streams {
                        out.push((s.clone(), env.clone()));
                    }
                }
            }
            out
        };

        for (stream_arc, env) in deliveries {
            let _ = self.write_envelope(&stream_arc, &env);
        }
    }

    /// Writes a single S2C 8-byte framed envelope to a client socket, auto-compressing large payloads.
    pub fn write_envelope(
        &self,
        stream_arc: &Arc<Mutex<TcpStream>>,
        env: &S2cEnvelope,
    ) -> Result<(), String> {
        let raw_preview = env.to_amf3_bytes().map_err(|e| e.to_string())?;
        let compress = raw_preview.len() >= self.config.compress_s2c_threshold;
        let bytes =
            encode_s2c_single_frame(&self.tx_encoder, env, compress).map_err(|e| e.to_string())?;
        let mut guard = stream_arc
            .lock()
            .map_err(|_| "poisoned TCP stream mutex".to_string())?;
        guard.write_all(&bytes).map_err(|e| e.to_string())?;
        guard.flush().map_err(|e| e.to_string())
    }

    /// Delivers queued peer pushes across active TCP connections.
    pub fn broadcast_peer_pushes(&self, peer_envelopes: Vec<(u64, S2cEnvelope)>) {
        if peer_envelopes.is_empty() {
            return;
        }
        let targets: Vec<(Arc<Mutex<TcpStream>>, S2cEnvelope)> = {
            let Ok(guard) = self.inner.lock() else {
                return;
            };
            let mut out = Vec::new();
            for (target_uid, env) in peer_envelopes {
                if let Some(streams) = guard.peers.get(&target_uid) {
                    for s in streams {
                        out.push((s.clone(), env.clone()));
                    }
                }
            }
            out
        };
        for (stream_arc, env) in targets {
            let _ = self.write_envelope(&stream_arc, &env);
        }
    }

    /// Routes any GServer (`vnsg2`) RPC request through auth, bootstrap, persistence, and gameplay.
    pub fn handle_rpc(
        &self,
        session: &mut ConnectionSession,
        req: &gserver_protocol::RpcRequest,
    ) -> HandledRpc {
        let now_ts = Self::now_unix_secs();
        let now_i64 = now_ts as i64;

        if matches!(req.method.as_str(), "ping" | "user.ping" | "tmUser.ping") {
            return HandledRpc {
                caller_envelopes: vec![S2cEnvelope::ping().with_time(now_i64)],
                peer_envelopes: Vec::new(),
            };
        }

        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                return Self::err_reply(req, "internal_lock_error", now_i64);
            }
        };

        let (norm_world_method, req_is_tm) = normalize_player_method(&req.method);

        // ------------------------------------------------------------------
        // Stage A: Pre-Login & Character Creation Handshake
        // ------------------------------------------------------------------
        match norm_world_method.as_str() {
            "user.login" => {
                if session.is_secondary_channel {
                    return Self::err_reply(req, "secondary_channel_forbidden", now_i64);
                }
                let login_tbl = req.args.first();
                let pid_opt = login_tbl
                    .and_then(|v| v.get_field("pid"))
                    .and_then(|v| {
                        v.as_str()
                            .map(ToOwned::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    });
                let pid = match pid_opt {
                    Some(p) if !p.is_empty() => p,
                    _ if !self.config.verify_tickets => "win32_guest_0001".to_string(),
                    _ => return Self::err_reply(req, "invalid_login_hash", now_i64),
                };
                let qid_opt = login_tbl
                    .and_then(|v| v.get_field("qid"))
                    .and_then(|v| {
                        v.as_str()
                            .map(ToOwned::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    });
                let hash = login_tbl
                    .and_then(|v| v.get_field("hash"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let server_id_opt = login_tbl
                    .and_then(|v| v.get_field("serverID"))
                    .and_then(Value::as_str);
                let uuid_opt = match login_tbl.and_then(|v| v.get_field("uuid")) {
                    Some(v) => v.as_str(),
                    None => req.args.get(1).and_then(Value::as_str),
                };

                if self.config.verify_tickets
                    && self
                        .mapi
                        .consume_issued_game_hash(
                            hash,
                            &pid,
                            qid_opt.as_deref(),
                            server_id_opt,
                            uuid_opt,
                        )
                        .is_none()
                {
                    return Self::err_reply(req, "invalid_login_hash", now_i64);
                }

                let qid = qid_opt.unwrap_or_else(|| pid.clone());
                let raw_server_id = server_id_opt.unwrap_or("game2900161");
                let group_id = raw_server_id
                    .strip_prefix("game")
                    .unwrap_or(raw_server_id)
                    .to_string();

                // Ensure account exists in persistent store (preserving MAPI credentials if present)
                if guard.store.get_account(&pid).is_none() {
                    if let Some(mapi_acct) = self.mapi.get_account_snapshot_by_pid(&pid) {
                        let acc = persisted_to_player_account(&mapi_acct, now_ts);
                        let _ = guard.store.upsert_account_from_mapi(acc, now_ts);
                    } else {
                        let uname = format!("acct_{pid}");
                        let _ = guard.store.register_account(
                            pid.clone(),
                            qid.clone(),
                            uname,
                            hash.to_string(),
                            now_ts,
                        );
                    }
                }

                guard.token_seq += 1;
                let tok = format!("tok_{}", guard.token_seq);
                session.authenticated_pid = Some(pid);
                session.qid = qid;
                session.group_id = if group_id.is_empty() {
                    self.config.starter.default_group_id.clone()
                } else {
                    group_id
                };
                session.session_token = tok.clone();
                session.logged_in_uid = None;
                session.is_royal_city = false;
                session.is_secondary_channel = false;
                if req_is_tm {
                    session.is_tm = true;
                }

                let env = S2cEnvelope::ok_response(&req.callback_name, Value::String("ok".into()))
                    .with_token(tok)
                    .with_time(now_i64);
                return HandledRpc {
                    caller_envelopes: vec![env],
                    peer_envelopes: Vec::new(),
                };
            }

            "user.getUserBeforLogin" => {
                let Some(ref pid) = session.authenticated_pid else {
                    return Self::err_reply(req, "not_authenticated", now_i64);
                };
                if session.is_secondary_channel {
                    return Self::err_reply(req, "secondary_channel_forbidden", now_i64);
                }
                if self.config.strict_session
                    && !session.session_token.is_empty()
                    && req.token != session.session_token
                {
                    return Self::err_reply(req, "invalid_session_token", now_i64);
                }
                if req_is_tm {
                    session.is_tm = true;
                }
                let ret_val = match guard.store.get_player_for_account(pid, &session.group_id) {
                    Some(profile) => player_json_to_amf3(&profile.to_vnsg2_user_before_login()),
                    None => Value::empty_array(),
                };
                return Self::ok_reply(req, session, ret_val, now_i64);
            }

            "user.getRandomName" => {
                if session.is_secondary_channel {
                    return Self::err_reply(req, "secondary_channel_forbidden", now_i64);
                }
                if self.config.strict_session
                    && !session.session_token.is_empty()
                    && req.token != session.session_token
                {
                    return Self::err_reply(req, "invalid_session_token", now_i64);
                }
                if req_is_tm {
                    session.is_tm = true;
                }
                let count = req
                    .args
                    .first()
                    .and_then(Value::as_i64)
                    .unwrap_or(10)
                    .clamp(1, 20) as usize;
                let gender = req.args.get(1).and_then(Value::as_i64).unwrap_or(1);
                let ret_val = catalog_amf3_to_protocol(&build_random_names_ret(count, gender));
                return Self::ok_reply(req, session, ret_val, now_i64);
            }

            "user.createUser" => {
                let Some(pid) = session.authenticated_pid.clone() else {
                    return Self::err_reply(req, "not_authenticated", now_i64);
                };
                if session.is_secondary_channel {
                    return Self::err_reply(req, "secondary_channel_forbidden", now_i64);
                }
                if self.config.strict_session
                    && !session.session_token.is_empty()
                    && req.token != session.session_token
                {
                    return Self::err_reply(req, "invalid_session_token", now_i64);
                }
                let utid = match req.args.first() {
                    None | Some(Value::Null | Value::Undefined) => 1u32,
                    Some(v) => match v.as_i64().and_then(|n| u32::try_from(n).ok()) {
                        Some(u) if u > 0 => u,
                        _ => return Self::err_reply(req, "invalid_utid", now_i64),
                    },
                };
                if protagonist_by_utid(utid).is_none() {
                    return Self::err_reply(req, "invalid_utid", now_i64);
                }
                let uname = req
                    .args
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if guard
                    .gameplay
                    .players
                    .values()
                    .any(|p| p.uname == uname)
                {
                    return Self::err_reply(req, "uname_used", now_i64);
                }

                match guard
                    .store
                    .create_character(&pid, &session.group_id, utid, &uname, now_ts)
                {
                    Ok(profile) => {
                        let uid = profile.uid;
                        // Persist default tutorial completion (`guide_id = 240`) so `MainLoading` reaches 100% cleanly!
                        let _ = guard.store.mutate_player(uid, now_ts, |p| {
                            p.set_user_config("guide_id", PlayerJson::Int(240))?;
                            p.set_user_config("is_first_fighten", PlayerJson::Bool(true))?;
                            p.set_user_config(
                                "opened_copy_chapters",
                                PlayerJson::Array(vec![PlayerJson::Int(1001)]),
                            )
                        });
                        if let Some(updated) = guard.store.get_player(uid) {
                            let gp = profile_to_gameplay_state_with_store(
                                updated,
                                Some(&self.data_store),
                            );
                            guard.gameplay.register_player(gp);
                        }
                        // Seed welcome starter gift in MailBox & Reward Center (`reward.getRewardList`)
                        let _ = guard.gameplay.mail_center.send_system_mail(
                            uid,
                            1,
                            "Quà Chào Mừng Chúa Công GServer",
                            "Chúc Chúa Công chinh phạt Tam Quốc bách chiến bách thắng!",
                            vec![
                                RewardEntry::Gold(10_000),
                                RewardEntry::Item { tid: 16012, qty: 10 },
                            ],
                            now_ts,
                        );
                        let WorldInner {
                            ref mut store,
                            ref gameplay,
                            ..
                        } = *guard;
                        let copy_prog =
                            dto_to_player_json(&gameplay.copy.export_player_progress(uid));
                        let raffle_opt = gameplay.raffle.export_state(uid);
                        let _ = store.mutate_player(uid, now_ts, |prof| {
                            if let PlayerJson::Object(cp_map) = copy_prog {
                                prof.copy_progress = cp_map;
                            }
                            if let Some(ref rst) = raffle_opt {
                                export_raffle_state_to_profile(rst, prof);
                            }
                            export_gameplay_engines_to_profile(gameplay, uid, prof);
                            Ok(())
                        });
                        self.refresh_mapi_roles(&guard.store, &pid);
                        if req_is_tm {
                            session.is_tm = true;
                        }
                        return Self::ok_reply(
                            req,
                            session,
                            Value::String("ok".into()),
                            now_i64,
                        );
                    }
                    Err(e) => {
                        return Self::err_reply(req, &format!("create_failed:{e}"), now_i64);
                    }
                }
            }

            "user.userLogin" => {
                let Some(pid) = session.authenticated_pid.clone() else {
                    return Self::err_reply(req, "not_authenticated", now_i64);
                };
                if session.is_secondary_channel {
                    return Self::err_reply(req, "secondary_channel_forbidden", now_i64);
                }
                if self.config.strict_session
                    && !session.session_token.is_empty()
                    && req.token != session.session_token
                {
                    return Self::err_reply(req, "invalid_session_token", now_i64);
                }
                let requested_uid = match req.args.first() {
                    None | Some(Value::Null | Value::Undefined) => 0u64,
                    Some(v) => match v
                        .as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    {
                        Some(n) if n >= 0 => n as u64,
                        _ => return Self::err_reply(req, "forbidden_uid", now_i64),
                    },
                };
                let resolved_uid = if requested_uid > 0 {
                    let Some(player) = guard.store.get_player(requested_uid) else {
                        return Self::err_reply(req, "forbidden_uid", now_i64);
                    };
                    let session_group = session
                        .group_id
                        .strip_prefix("game")
                        .unwrap_or(&session.group_id);
                    let player_group = player
                        .group_id
                        .strip_prefix("game")
                        .unwrap_or(&player.group_id);
                    if player.pid != pid
                        || (!session_group.is_empty() && player_group != session_group)
                    {
                        return Self::err_reply(req, "forbidden_uid", now_i64);
                    }
                    requested_uid
                } else {
                    guard
                        .store
                        .get_player_for_account(&pid, &session.group_id)
                        .map(|p| p.uid)
                        .unwrap_or(0)
                };

                match guard.store.record_user_login(resolved_uid, now_ts) {
                    Ok(status_str) => {
                        if status_str == "ok" {
                            session.logged_in_uid = Some(resolved_uid);
                            if req_is_tm {
                                session.is_tm = true;
                            }
                            if !guard.gameplay.players.contains_key(&resolved_uid) {
                                let prof_opt = guard.store.get_player(resolved_uid).cloned();
                                if let Some(prof) = prof_opt {
                                    guard.gameplay.register_player(
                                        profile_to_gameplay_state_with_store(
                                            &prof,
                                            Some(&self.data_store),
                                        ),
                                    );
                                    if let Some(raffle_st) = import_raffle_state_from_profile(&prof) {
                                        guard.gameplay.raffle.import_state(resolved_uid, raffle_st);
                                    }
                                    if !prof.copy_progress.is_empty() {
                                        let cp_dto = player_json_to_dto(&PlayerJson::Object(
                                            prof.copy_progress.clone(),
                                        ));
                                        guard
                                            .gameplay
                                            .copy
                                            .import_player_progress(resolved_uid, &cp_dto);
                                    }
                                    let import_cg = guard.store.cross_guild_state().is_none();
                                    let gp = &mut guard.gameplay;
                                    import_gameplay_engines_from_profile_with_options(
                                        gp,
                                        &prof,
                                        import_cg,
                                    );
                                    gp.cross_guild.sync_players(&mut gp.players);
                                }
                            }
                        }
                        return Self::ok_reply(req, session, Value::String(status_str), now_i64);
                    }
                    Err(_) => {
                        return Self::ok_reply(req, session, Value::String("fail".into()), now_i64);
                    }
                }
            }

            "imperialcity.login" | "crossGuildWar.login" => {
                let is_super_map = norm_world_method == "crossGuildWar.login";
                let server_id_str = req
                    .args
                    .first()
                    .and_then(|v| {
                        v.as_str()
                            .map(ToOwned::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    })
                    .unwrap_or_else(|| self.config.starter.default_group_id.clone());
                let group_id = server_id_str
                    .strip_prefix("game")
                    .unwrap_or(&server_id_str);
                let pid_arg = req
                    .args
                    .get(1)
                    .and_then(|v| {
                        v.as_str()
                            .map(ToOwned::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    })
                    .unwrap_or_default();
                let explicit_uid_arg = match req.args.get(2) {
                    None | Some(Value::Null | Value::Undefined) => None,
                    Some(v) => match v.as_i64().and_then(|n| u64::try_from(n).ok()) {
                        Some(u) if u > 0 => Some(u),
                        _ => return Self::err_reply(req, "not_authenticated", now_i64),
                    },
                };

                let matched = if let Some(cur_uid) = session.logged_in_uid {
                    if self.config.strict_session
                        && !session.session_token.is_empty()
                        && req.token != session.session_token
                    {
                        return Self::err_reply(req, "invalid_session_token", now_i64);
                    }
                    guard.store.get_player(cur_uid).cloned().filter(|p| {
                        pid_arg.is_empty() || p.pid == pid_arg
                    })
                } else {
                    if pid_arg.is_empty() {
                        return Self::err_reply(req, "not_authenticated", now_i64);
                    }
                    if session
                        .authenticated_pid
                        .as_deref()
                        .is_some_and(|auth_pid| auth_pid != pid_arg)
                    {
                        return Self::err_reply(req, "not_authenticated", now_i64);
                    }
                    let prof_opt = guard
                        .store
                        .get_player_for_account(&pid_arg, group_id)
                        .cloned()
                        .or_else(|| {
                            Self::collect_all_persisted_profiles(&guard.store)
                                .into_iter()
                                .find(|p| p.pid == pid_arg)
                        });
                    let Some(prof) = prof_opt else {
                        return Self::err_reply(req, "not_authenticated", now_i64);
                    };
                    if let Some(uid_check) = explicit_uid_arg {
                        if uid_check != prof.uid {
                            return Self::err_reply(req, "not_authenticated", now_i64);
                        }
                    }

                    guard.secondary_grants.retain(|g| now_ts <= g.expires_at);
                    let has_active_primary = guard
                        .peers
                        .get(&prof.uid)
                        .is_some_and(|streams| !streams.is_empty());
                    if !has_active_primary {
                        return Self::err_reply(req, "not_authenticated", now_i64);
                    }
                    let grant_idx = guard.secondary_grants.iter().position(|g| {
                        g.uid == prof.uid
                            && g.pid == prof.pid
                            && g.is_super_map == is_super_map
                            && (req.token.is_empty()
                                || req.token == "0"
                                || req.token == g.token)
                    });
                    let Some(idx) = grant_idx else {
                        return Self::err_reply(req, "not_authenticated", now_i64);
                    };
                    guard.secondary_grants.swap_remove(idx);
                    Some(prof)
                };

                let Some(prof) = matched else {
                    return Self::ok_reply(
                        req,
                        session,
                        Value::map([("ret", Value::String("fail".into()))]),
                        now_i64,
                    );
                };

                let resolved_uid = prof.uid;
                if !guard.gameplay.players.contains_key(&resolved_uid) {
                    guard
                        .gameplay
                        .register_player(profile_to_gameplay_state_with_store(
                            &prof,
                            Some(&self.data_store),
                        ));
                    if let Some(raffle_st) = import_raffle_state_from_profile(&prof) {
                        guard.gameplay.raffle.import_state(resolved_uid, raffle_st);
                    }
                    if !prof.copy_progress.is_empty() {
                        let cp_dto =
                            player_json_to_dto(&PlayerJson::Object(prof.copy_progress.clone()));
                        guard
                            .gameplay
                            .copy
                            .import_player_progress(resolved_uid, &cp_dto);
                    }
                    let import_cg = guard.store.cross_guild_state().is_none();
                    let gp = &mut guard.gameplay;
                    import_gameplay_engines_from_profile_with_options(
                        gp,
                        &prof,
                        import_cg,
                    );
                    gp.cross_guild.sync_players(&mut gp.players);
                }

                if session.logged_in_uid.is_none() {
                    session.authenticated_pid = Some(prof.pid.clone());
                    session.group_id = prof.group_id.clone();
                    session.logged_in_uid = Some(resolved_uid);
                    session.is_secondary_channel = true;
                    if !is_super_map {
                        session.is_royal_city = true;
                    }
                }
                if session.session_token.is_empty() {
                    guard.token_seq += 1;
                    session.session_token = format!("tok_{}", guard.token_seq);
                }
                if req_is_tm || req.method.starts_with("tm") {
                    session.is_tm = true;
                }
                let ret_val = if is_super_map {
                    Value::map([
                        ("ret", Value::String("ok".into())),
                        ("uid", u64_to_amf3(resolved_uid)),
                        ("server_id", Value::Int(prof.server_id as i32)),
                    ])
                } else {
                    dto_to_amf3(
                        &TownRoomManager::imperial_city_login_dto(resolved_uid, &server_id_str),
                        true,
                    )
                };
                return Self::ok_reply(req, session, ret_val, now_i64);
            }

            "user.stat" | "user.guideEvent" => {
                if req_is_tm {
                    session.is_tm = true;
                }
                return Self::ok_reply(req, session, Value::String("ok".into()), now_i64);
            }

            _ => {}
        }

        // ------------------------------------------------------------------
        // Stage B/C/D/E: Logged-In Bootstrap + Full Gameplay RPCs
        // ------------------------------------------------------------------
        let Some(uid) = session.logged_in_uid else {
            return Self::err_reply(req, "user_not_logged_in", now_i64);
        };
        if self.config.strict_session && req.token != session.session_token {
            return Self::err_reply(req, "invalid_session_token", now_i64);
        }
        if session.is_secondary_channel && !is_allowed_secondary_rpc(&norm_world_method) {
            return Self::err_reply(req, "secondary_channel_forbidden", now_i64);
        }

        if req_is_tm || req.method.starts_with("timeMachine") {
            session.is_tm = true;
        } else if req.method == "user.getUser" {
            session.is_tm = false;
        }

        // Check `PlayerStore`-backed progression, bag, hero, squad, arming, forge & extended RPCs
        let WorldInner {
            ref mut store,
            ref mut gameplay,
            ..
        } = *guard;
        if let Some(player_res) =
            try_handle_player_rpc(store, gameplay, &self.data_store, uid, req, now_ts)
        {
            if matches!(
                norm_world_method.as_str(),
                "formation.getOtherPositionInfo" | "formation.getOtherServerPositionInfo"
            ) {
                if let Err(ref code) = player_res {
                    if code == "target_player_not_found" {
                        if let Some(target_uid) = req.args.first().and_then(Value::as_i64) {
                            if target_uid > 0 {
                                if let Some(snap_form) =
                                    self.bxh_snapshot.get_other_formation(target_uid as u64)
                                {
                                    return Self::ok_reply(req, session, snap_form, now_i64);
                                }
                            }
                        }
                    }
                }
            }
            return match player_res {
                Ok(ok) => {
                    if let Some(ref pid) = ok.refresh_roles_pid {
                        self.refresh_mapi_roles(store, pid);
                    }
                    let mut main_env =
                        S2cEnvelope::ok_response(&req.callback_name, ok.ret).with_time(now_i64);
                    if !session.session_token.is_empty() {
                        main_env = main_env.with_token(session.session_token.clone());
                    }
                    let caller_envelopes = assemble_ordered_caller_envelopes(main_env, ok.caller_pushes);
                    HandledRpc {
                        caller_envelopes,
                        peer_envelopes: ok.peer_pushes,
                    }
                }
                Err(code) => Self::err_reply(req, &code, now_i64),
            };
        }

        match norm_world_method.as_str() {
            "user.getUser" => {
                let Some(profile) = guard.store.get_player(uid) else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                let live_cg_id = guard
                    .gameplay
                    .cross_guild
                    .get_guild_for_player(uid)
                    .map_or(0, |g| g.guild_id);
                let mut user_json = profile.to_vnsg2_get_user();
                if let PlayerJson::Object(ref mut map) = user_json {
                    // Emit `fight_force_max` as numeric so both Lua arithmetic and `tonumber()` succeed!
                    map.insert(
                        "fight_force_max".to_string(),
                        PlayerJson::UInt(profile.fight_force_max),
                    );
                    map.insert("cross_guild_id".to_string(), PlayerJson::from(live_cg_id));
                    map.insert(
                        "tm_cross_guild_id".to_string(),
                        PlayerJson::from(live_cg_id),
                    );
                    // `hero_position_map` and `hero_partner_map` are client-side config tables
                    // built by `UserData:initConfig()` with integer keys `1..6` from
                    // `current_config.db` and must not be sent/clobbered by the server.
                    map.remove("hero_position_map");
                    map.remove("hero_partner_map");
                }
                let ret_val = player_json_to_amf3(&user_json);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "user.enter" => {
                let Some(profile) = guard.store.get_player(uid) else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                let live_cg_id = guard
                    .gameplay
                    .cross_guild
                    .get_guild_for_player(uid)
                    .map_or(0, |g| g.guild_id);
                let mut user_json = profile.to_vnsg2_get_user();
                if let PlayerJson::Object(ref mut map) = user_json {
                    map.insert(
                        "fight_force_max".to_string(),
                        PlayerJson::UInt(profile.fight_force_max),
                    );
                    map.insert("cross_guild_id".to_string(), PlayerJson::from(live_cg_id));
                    map.insert(
                        "tm_cross_guild_id".to_string(),
                        PlayerJson::from(live_cg_id),
                    );
                    map.remove("hero_position_map");
                    map.remove("hero_partner_map");
                    // `EnTimeMachineProxy.lua:67` only runs `g.mainData_TM.userdata:parseData(ret)`
                    // when `ret["ret"] ~= "isok"` (client uses `"isok"` only as a local cached sentinel).
                    map.insert("ret".to_string(), PlayerJson::Str("ok".to_string()));
                }
                let ret_val = player_json_to_amf3(&user_json);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "switchfunc.getSwitch" => {
                let Some(profile) = guard.store.get_player(uid) else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                let player_lv = profile.level;
                let _player_vip = profile.vip;
                let cleared = guard.gameplay.copy.cleared_stage_ids(uid);

                let mut unlocked_set: BTreeSet<u32> = [
                    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 15, 16, 18, 20, 24, 25, 30, 31, 32,
                    35, 36, 44, 48, 49, 51, 56, 57, 58, 62, 67, 122, 129, 163, 168, 186, 200, 203,
                    209, 220, 221, 237, 239, 242, 244, 246, 247, 249, 250, 251, 252, 253, 254, 256,
                    262,
                ]
                .into_iter()
                .collect();

                let rules = if req_is_tm {
                    TM_FUNCTION_NODE_RULES
                } else {
                    FUNCTION_NODE_RULES
                };
                for &(node_id, req_lv, req_strongh) in rules {
                    let lv_ok = req_lv > 0 && req_lv < 999 && player_lv >= req_lv;
                    let stage_ok = req_strongh > 0 && cleared.contains(&req_strongh);
                    if lv_ok || stage_ok {
                        unlocked_set.insert(node_id);
                    }
                }

                let unlocked = Value::dense_array(
                    unlocked_set
                        .into_iter()
                        .map(|id| Value::Int(id as i32))
                        .collect(),
                );
                Self::ok_reply(req, session, unlocked, now_i64)
            }

            "user.getVaConfig" => {
                let Some(profile) = guard.store.get_player(uid) else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                // Start from `VaConfig::default()` (`guide_id = 240`, `is_first_fighten = true`, etc.)
                // and overlay any custom keys stored in `profile.va_config`!
                let mut base = catalog_amf3_to_protocol(&VaConfig::default().to_amf3());
                if let Value::Object(ref mut obj) = base {
                    for (k, v) in &profile.va_config {
                        obj.insert(k.clone(), player_json_to_amf3(v));
                    }
                }
                Self::ok_reply(req, session, base, now_i64)
            }

            "user.setVaConfig" => {
                let Some(k) = req.args.first().and_then(Value::as_str) else {
                    return Self::err_reply(req, "missing_vaconfig_key", now_i64);
                };
                let Some(v) = req.args.get(1) else {
                    return Self::err_reply(req, "missing_vaconfig_val", now_i64);
                };
                let key_owned = k.to_string();
                let pj = amf3_to_player_json(v);
                if let Err(e) = guard
                    .store
                    .mutate_player(uid, now_ts, |p| p.set_user_config(key_owned, pj))
                {
                    return Self::err_reply(req, &format!("vaconfig_failed:{e}"), now_i64);
                }
                Self::ok_reply(req, session, Value::String("ok".into()), now_i64)
            }

            "formation.get" => {
                let Some(profile) = guard.store.get_player(uid) else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                // `FormationPanel.lua:20` ONLY renders the 6 visible cells `pos_list = {2, 3, 5, 6, 8, 9}`
                // (`DEFAULT_CELLS = [3, 6, 9, 2, 5, 8]`), and every hid must exist in `allHeros`!
                const DEFAULT_CELLS: [u8; 6] = [3, 6, 9, 2, 5, 8];
                let mut used_cells: BTreeMap<u8, u64> = BTreeMap::new();
                let mut unplaced_hids: Vec<u64> = Vec::new();
                for (&cell, &hid) in &profile.formation.grid_formation {
                    if hid > 0 && profile.heroes.contains_key(&hid) {
                        if is_valid_battle_grid_cell(cell) && !used_cells.contains_key(&cell) {
                            used_cells.insert(cell, hid);
                        } else {
                            unplaced_hids.push(hid);
                        }
                    }
                }
                for hid in unplaced_hids {
                    if let Some(&free_cell) =
                        DEFAULT_CELLS.iter().find(|c| !used_cells.contains_key(c))
                    {
                        used_cells.insert(free_cell, hid);
                    }
                }
                if used_cells.is_empty() {
                    for (idx, slot) in (1..=6u8).enumerate() {
                        if let Some(&hid) = profile.formation.position.get(&slot) {
                            if hid > 0 && profile.heroes.contains_key(&hid) {
                                used_cells.insert(DEFAULT_CELLS[idx], hid);
                            }
                        }
                    }
                }
                let grid_entries: Vec<(String, Value)> = used_cells
                    .into_iter()
                    .map(|(cell, hid)| (cell.to_string(), u64_to_amf3(hid)))
                    .collect();
                let formation_val = if grid_entries.is_empty() {
                    Value::empty_array()
                } else {
                    Value::map(grid_entries.clone())
                };
                let grid_val = if grid_entries.is_empty() {
                    Value::empty_array()
                } else {
                    Value::map(grid_entries)
                };
                let ret_val = Value::map([
                    ("formation", formation_val),
                    ("grid_formation", grid_val),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "formation.getPositionInfo" => {
                let Some(profile) = guard.store.get_player(uid) else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                let mut pos_json = profile.formation.to_vnsg2_position_info(&profile.heroes);
                // Keep `position` occupied-only (no 0 entries, because HeroFormationData.lua:185-188
                // iterates `pairs(self["position"])` without skipping hid == 0)
                // AND ensure `allHeros` contains every hero in `profile.heroes`!
                if let PlayerJson::Object(ref mut map) = pos_json {
                    let mut heros_map = BTreeMap::new();
                    for (&hid, hero) in &profile.heroes {
                        heros_map.insert(hid.to_string(), hero.to_vnsg2_hero_info());
                    }
                    map.insert("allHeros".to_string(), PlayerJson::Object(heros_map));
                }
                let ret_val = player_json_to_amf3(&pos_json);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "bag.bagInfo" => {
                let Some(profile) = guard.store.get_player(uid) else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                let ret_val = player_json_to_amf3(&profile.inventory.to_vnsg2_bag_info());
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "copy.getCopy" | "timeMachineCopy.getCopy" => {
                let copy_is_tm = req_is_tm
                    || req.method.starts_with("timeMachineCopy.")
                    || norm_world_method.starts_with("timeMachineCopy.");
                let chap_id = match crate::player_rpcs::parse_optional_positive_u32(
                    req.args.first(),
                    "invalid_copy_stage",
                ) {
                    Ok(opt) => opt.unwrap_or(1001),
                    Err(code) => return Self::err_reply(req, &code, now_i64),
                };
                let gp_dto = guard.gameplay.copy.get_chapter_ext(uid, chap_id, copy_is_tm);
                let mut ret_val = dto_to_amf3(&gp_dto, true);
                // Populate `va_copy` required by `CopyInfoDataController` & `MainScene:isGuideFirstFight`!
                // Scope first-fight tutorial synthesis strictly to chapter 1001 (`100101`).
                let mut va_copy_entries: Vec<(String, Value)> = Vec::new();
                if let Some(info_map) = gp_dto.get("va_copy_info").and_then(|v| v.as_map()) {
                    for (stage_k, rec) in info_map {
                        let raw_stars = rec.get("star").and_then(|s| s.as_i64()).unwrap_or(0);
                        let stars = if !copy_is_tm
                            && chap_id == 1001
                            && stage_k == "100101"
                            && raw_stars == 0
                        {
                            3
                        } else {
                            raw_stars
                        };
                        let reset_num = rec.get("reset_num").and_then(|r| r.as_i64()).unwrap_or(0);
                        let pass_num = rec.get("pass").and_then(|p| p.as_i64()).unwrap_or(0);
                        let effective_pass = if pass_num > 0 {
                            pass_num
                        } else if stars > 0 {
                            1
                        } else {
                            0
                        };
                        let box_status =
                            rec.get("box_status").and_then(|b| b.as_i64()).unwrap_or(0);
                        va_copy_entries.push((
                            stage_k.clone(),
                            Value::map([
                                ("reset", Value::Int(reset_num as i32)),
                                ("normal_star", Value::Int(stars as i32)),
                                ("star_status", Value::Int(0)),
                                ("pass", Value::Int(effective_pass as i32)),
                                (
                                    "box_reward",
                                    Value::Int(if box_status >= 2 { 1 } else { 0 }),
                                ),
                            ]),
                        ));
                    }
                }
                if !copy_is_tm
                    && chap_id == 1001
                    && !va_copy_entries.iter().any(|(k, _)| k == "100101")
                {
                    va_copy_entries.push((
                        "100101".to_string(),
                        Value::map([
                            ("reset", Value::Int(0)),
                            ("normal_star", Value::Int(3)),
                            ("star_status", Value::Int(0)),
                            ("pass", Value::Int(1)),
                            ("box_reward", Value::Int(0)),
                        ]),
                    ));
                }
                if let Value::Object(ref mut obj) = ret_val {
                    obj.insert("va_copy", Value::map(va_copy_entries));
                }
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "halidom.getInfo" => {
                let ret_val = Value::map([
                    ("current", Value::Int(1)),
                    ("halidomInfo", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }



            "lordwar.getLordInfo"
            | "crossClanBattle.getInfo"
            | "crossClanBattle.getMyInfo" => {
                let ret_val = Value::map([
                    ("ret", Value::String("no".into())),
                    ("round", Value::Int(0)),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "crossClanBattle.getPromotionInfo" => {
                let ret_val = Value::map([
                    ("arrProGuild", Value::empty_array()),
                    ("round", Value::Int(0)),
                    ("status", Value::Int(0)),
                    ("subRound", Value::Int(0)),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "shareInvite.getInfo" | "activityShareInvite.getInfo" => {
                let ret_val = Value::map([
                    ("va_rec_share", Value::empty_array()),
                    ("va_rec_invite", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "activity4YearBonFire.getInfo" => {
                let ret_val = Value::map([
                    ("score", Value::Int(0)),
                    ("num", Value::Int(0)),
                    ("position", Value::Int(0)),
                    ("total_num", Value::Int(0)),
                    ("va_reward", Value::empty_array()),
                    ("va_server_reward", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "activityBinding.getInfo" => {
                let ret_val = Value::map([
                    ("isOpen", Value::Bool(false)),
                    ("isBind", Value::Int(1)),
                    ("isReceive", Value::Int(1)),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "godAnimalAdventure.getInfo" => {
                Self::ok_reply(req, session, Value::String("not open".into()), now_i64)
            }

            "opencarnival.getOpenAchieve"
            | "opencarnivaltwo.getOpenAchieve"
            | "opencarnivalthree.getOpenAchieve"
            | "friendEnergy.getReceiveEnergyList"
            | "friend.getRequestFriendList"
            | "friend.getRecommendFriendList"
            | "friend.getBlackList"
            | "friend.findFriend"
            | "lordwar.getTempleInfo"
            | "crossClanBattle.getTempleInfo"
            | "activityAnswer.getInfo"
            | "bingfu.getInfo"
            | "heroSkin.getAllHeroSkin"
            | "share.getSharedInfo"
            | "returnServerSign.getInfo"
            | "levelRecharge.getInfo"
            | "activitytask.getInfo"
            | "activitySignInJoy.getInfo" | "activityLoginGiveGold.getInfo"
            | "activityFestivalReturn.getInfo"
            | "festivalYuanXiao.getInfo"
            | "activityFestivalValentine.getInfo"
            | "activitySevenStar.getInfo"
            | "activityPower.getInfo"
            | "joss.getJossInfo"
            | "clanRobGrain.getMyInfo"
            | "activityHeroGift.getInfo"
            | "huntDeer.getInfo"
            | "activityTKCeremony.getBaseInfo"
            | "activityJigsaw.getInfo"
            | "activityFestivalLanternriddle.getInfo"
            | "timeLimitRecharge.getInfo"
            | "juBaoPen.getInfo"
            | "activityRechargeCustomize.getInfo"
            | "activityTimeLimitGift.getInfo"
            | "activityPhoto.getInfo"
            | "activityForwardPurchase.getInfo"
            | "activityAnniversary6SignIn.getInfo" => {
                Self::ok_reply(req, session, Value::empty_array(), now_i64)
            }

            "smallgame.getInfo" => {
                let ret_val = catalog_amf3_to_protocol(&EnterViewSnapshot::default().to_amf3());
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "barrage.get" => {
                let ret_val = catalog_amf3_to_protocol(&BarrageState::default().to_amf3());
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "barrage.enterRoom"
            | "barrage.leaveRoom"
            | "barrage.set"
            | "newYearGift.enter"
            | "newYearGift.leave" => Self::ok_reply(req, session, Value::Bool(true), now_i64),

            "barrage.sendBarrage" => {
                let Some(profile) = guard.store.get_player(uid).cloned() else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                let msg = req
                    .args
                    .get(1)
                    .and_then(Value::as_str)
                    .or_else(|| req.args.first().and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string();
                let server_id_int = profile.server_id as i32;
                let mut payload = vec![
                    ("sender_uname", Value::String(profile.uname.clone())),
                    ("sender_uid", u64_to_amf3(uid)),
                    ("sender_utid", Value::Int(profile.utid as i32)),
                    ("server_id", Value::Int(server_id_int)),
                    ("group_id", Value::String(profile.group_id.clone())),
                    ("guild_id", Value::Int(0)),
                    ("message", Value::String(msg)),
                ];
                if profile.dress_id > 0 {
                    payload.push(("dress_id", Value::Int(profile.dress_id as i32)));
                }
                let push_env =
                    S2cEnvelope::push("re.barrage.sendmessage", Value::map(payload)).with_time(now_i64);
                let peer_envelopes: Vec<(u64, S2cEnvelope)> = guard
                    .peers
                    .keys()
                    .copied()
                    .filter(|&peer_uid| peer_uid != uid)
                    .map(|peer_uid| (peer_uid, push_env.clone()))
                    .collect();
                let mut main_env =
                    S2cEnvelope::ok_response(&req.callback_name, Value::Bool(true)).with_time(now_i64);
                if !session.session_token.is_empty() {
                    main_env = main_env.with_token(session.session_token.clone());
                }
                HandledRpc {
                    caller_envelopes: vec![main_env, push_env],
                    peer_envelopes,
                }
            }

            "newYearGift.getInfo" => {
                let ret_val = Value::map([
                    ("box_info", Value::empty_array()),
                    ("recive_info", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "barrage.getBarrageRecord" => {
                Self::ok_reply(req, session, Value::empty_array(), now_i64)
            }







            "praise.getPraiseInfo" => {
                let ret_val = Value::map([
                    ("praise_num", Value::Int(0)),
                    ("va_praise", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "lordwar.getPromotionInfo" => {
                let ret_val = Value::map([
                    ("round", Value::Int(0)),
                    ("winSubround", Value::Int(0)),
                    ("loseSubround", Value::Int(0)),
                    ("status", Value::Int(0)),
                    ("loseLord", Value::empty_array()),
                    ("winLord", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }



            "activityRechargeRebate.getInfo" => Self::ok_reply(
                req,
                session,
                Value::String("activity_close".to_string()),
                now_i64,
            ),

            "brochureStrategy.getInfo" => {
                let ret_val = Value::map([
                    ("brochure_strategy_level", Value::Int(1)),
                    ("va_brochure_strategy", Value::empty_array()),
                    ("va_get_brochure_strategy", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "evaluate.getHeroEvaluate" => {
                let htid = match crate::player_rpcs::parse_optional_nonneg_u32(req.args.first(), "invalid_htid") {
                    Ok(opt) => opt.unwrap_or(0),
                    Err(code) => return Self::err_reply(req, &code, now_i64),
                };
                let entries = guard.evaluates.get(&htid).cloned().unwrap_or_default();
                let mut praise_eids = Vec::new();
                let mut hot_evals = Vec::new();
                let mut other_evals = Vec::new();
                for e in entries {
                    if e.praised_uids.contains(&uid) {
                        praise_eids.push(Value::Int(e.eid as i32));
                    }
                    let va_msg = Value::map([
                        ("message", Value::String(e.message)),
                        ("sender_uid", u64_to_amf3(e.sender_uid)),
                        ("sender_uname", Value::String(e.sender_uname)),
                        ("sender_utid", Value::Int(e.sender_utid as i32)),
                    ]);
                    let item = Value::map([
                        ("eid", Value::Int(e.eid as i32)),
                        ("praise", Value::Int(e.praise as i32)),
                        ("negative", Value::Int(e.negative as i32)),
                        ("va_message", va_msg),
                    ]);
                    if e.praise > 0 {
                        hot_evals.push(item);
                    } else {
                        other_evals.push(item);
                    }
                }
                let ret_val = Value::map([
                    ("praiseEids", Value::dense_array(praise_eids)),
                    ("hotEvaluate", Value::dense_array(hot_evals)),
                    ("otherEvaluate", Value::dense_array(other_evals)),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "evaluate.doEvaluate" => {
                let Some(profile) = guard.store.get_player(uid).cloned() else {
                    return Self::err_reply(req, "player_missing", now_i64);
                };
                let htid = match crate::player_rpcs::parse_optional_nonneg_u32(req.args.first(), "invalid_htid") {
                    Ok(opt) => opt.unwrap_or(0),
                    Err(code) => return Self::err_reply(req, &code, now_i64),
                };
                let msg = req
                    .args
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                guard.eval_seq += 1;
                let eid = guard.eval_seq;
                guard
                    .evaluates
                    .entry(htid)
                    .or_default()
                    .push(HeroEvalEntry {
                        eid,
                        sender_uid: uid,
                        sender_uname: profile.uname,
                        sender_utid: profile.utid,
                        message: msg,
                        praise: 0,
                        negative: 0,
                        praised_uids: BTreeSet::new(),
                    });
                Self::ok_reply(req, session, Value::Int(eid as i32), now_i64)
            }

            "evaluate.praise" => {
                let eid = match crate::player_rpcs::parse_optional_positive_u32(req.args.first(), "invalid_eval_id") {
                    Ok(Some(v)) => v,
                    _ => return Self::err_reply(req, "invalid_eval_id", now_i64),
                };
                for list in guard.evaluates.values_mut() {
                    if let Some(entry) = list.iter_mut().find(|e| e.eid == eid) {
                        if entry.praised_uids.insert(uid) {
                            entry.praise += 1;
                        }
                        break;
                    }
                }
                Self::ok_reply(req, session, Value::String("ok".into()), now_i64)
            }

            "evaluate.negative" => {
                let eid = match crate::player_rpcs::parse_optional_positive_u32(req.args.first(), "invalid_eval_id") {
                    Ok(Some(v)) => v,
                    _ => return Self::err_reply(req, "invalid_eval_id", now_i64),
                };
                for list in guard.evaluates.values_mut() {
                    if let Some(entry) = list.iter_mut().find(|e| e.eid == eid) {
                        entry.negative += 1;
                        break;
                    }
                }
                Self::ok_reply(req, session, Value::String("ok".into()), now_i64)
            }

            "timeMachine.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("ret", Value::String("ok".into())),
                    ("is_open", Value::Bool(true)),
                ]),
                now_i64,
            ),

            "timeMachineCopy.getStronghRecord" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("first", Value::empty_array()),
                    ("min_fight_force", Value::empty_array()),
                    ("top10", Value::empty_array()),
                ]),
                now_i64,
            ),

            "heroTitle.getAllHeroTitle" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("titleData", Value::empty_array()),
                    ("equipTitle", Value::empty_array()),
                    ("equipAttrTitle", Value::empty_array()),
                ]),
                now_i64,
            ),

            "playerTitle.getAllPlayerTitle" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("titleArr", Value::empty_array()),
                    ("equipTitle", Value::Int(0)),
                    ("equipAttrTitle", Value::Int(0)),
                ]),
                now_i64,
            ),

            "collection.getInfo"
            | "collection.getOtherInfo"
            | "top.getOtherCollectionInfo"
            | "book.getBookInfo" => {
                let score_reward_status = Value::map([
                    ("page_1", Value::empty_array()),
                    ("page_2", Value::empty_array()),
                    ("page_3", Value::empty_array()),
                    ("page_4", Value::empty_array()),
                    ("page_5", Value::empty_array()),
                ]);
                let ret_val = Value::map([
                    ("1", Value::empty_array()),
                    ("2", Value::empty_array()),
                    ("3", Value::empty_array()),
                    ("4", Value::empty_array()),
                    ("5", Value::empty_array()),
                    ("6", Value::empty_array()),
                    ("7", Value::empty_array()),
                    ("8", Value::empty_array()),
                    ("9", Value::empty_array()),
                    ("10", Value::empty_array()),
                    ("scoreRewardStatus", score_reward_status),
                    ("likedRewardStatus", Value::empty_array()),
                    ("likedNum", Value::Int(0)),
                    ("todayLikeNum", Value::Int(0)),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }



            "generalBook.getInfo" => {
                let book_entry = || {
                    Value::map([
                        ("level", Value::Int(1)),
                        ("total_exp", Value::Int(0)),
                        ("star_exp", Value::empty_array()),
                    ])
                };
                let ret_val = Value::map([
                    ("1", book_entry()),
                    ("2", book_entry()),
                    ("3", book_entry()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }



            "friend.refuseAllFriend" => Self::ok_reply(req, session, Value::String("ok".into()), now_i64),

            "friend.getFriendInfo" => {
                let ret_val = Value::map([
                    ("friendList", Value::empty_array()),
                    ("blackList", Value::empty_array()),
                    ("todayPresentUids", Value::empty_array()),
                    ("todayReceiveTimes", Value::Int(0)),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }



            "envelopRain.getInfo" => Self::ok_reply(req, session, Value::Bool(false), now_i64),

            "job.getInfo" => {
                let ret_val = Value::map([
                    ("job", Value::Int(1)),
                    ("level", Value::Int(1)),
                    ("name", Value::Int(1)),
                    ("va_skill", Value::empty_array()),
                    ("va_equip", Value::empty_array()),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }





            "dressBrightBook.getInfo" => {
                let ret_val = Value::map([
                    ("attr_list", Value::empty_array()),
                    (
                        "book_list",
                        Value::map((1..=12).map(|id| (id.to_string(), Value::empty_array()))),
                    ),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "classicWar.getClassicWarInfo" => {
                let (uname, htid, fc, lv) = guard.store.get_player(uid).map_or_else(
                    || ("ChuaCong".to_string(), 1i32, 1_000u64, 1i32),
                    |p| {
                        (
                            p.uname.clone(),
                            p.utid.max(1) as i32,
                            p.fc,
                            p.level.max(1) as i32,
                        )
                    },
                );
                let time_cfg = Value::map([
                    ("period_bgn_time", u64_to_amf3(now_ts.saturating_sub(86_400))),
                    ("attack_end_time", u64_to_amf3(now_ts + 5 * 86_400)),
                    ("reward_end_time", u64_to_amf3(now_ts + 6 * 86_400)),
                    ("period_end_time", u64_to_amf3(now_ts + 7 * 86_400)),
                ]);
                let ret_val = Value::map([
                    ("ret", Value::String("ok".into())),
                    ("uname", Value::String(uname)),
                    ("htid", Value::Int(htid)),
                    ("fight_force", u64_to_amf3(fc)),
                    ("no_reward_num", Value::Int(0)),
                    ("rank", Value::Int(0)),
                    ("top_rank", Value::Int(0)),
                    ("reward_num", Value::Int(0)),
                    ("buy_num", Value::Int(0)),
                    ("point", Value::Int(0)),
                    ("team_title", Value::Int(1)),
                    ("today_level", Value::Int(lv)),
                    ("reward_info", Value::empty_array()),
                    ("myTeamInfo", Value::map([("ret", Value::String("no".into()))])),
                    ("time_config", time_cfg),
                ]);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "activityFestivalCouplet.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("reward", Value::Int(0)),
                    (
                        "today",
                        Value::dense_array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
                    ),
                ]),
                now_i64,
            ),

            "kingRoad.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("va_copy", Value::empty_array()),
                    ("pass_num", Value::Int(0)),
                ]),
                now_i64,
            ),

            "guild.getMemberInfo" => Self::ok_reply(
                req,
                session,
                Value::String("not_In_Guild".into()),
                now_i64,
            ),

            "guild.getGuildList" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("count", Value::Int(0)),
                    ("offset", Value::Int(0)),
                    ("data", Value::empty_array()),
                ]),
                now_i64,
            ),

            "mine.getSelfInfo" => Self::ok_reply(
                req,
                session,
                Value::map([("selfInfo", Value::empty_array())]),
                now_i64,
            ),

            "mine.getMyPageInfo" => {
                let page_id = req
                    .args
                    .get(1)
                    .and_then(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                    })
                    .filter(|&id| id > 0)
                    .unwrap_or(1001);
                Self::ok_reply(
                    req,
                    session,
                    Value::map([(page_id.to_string(), Value::empty_array())]),
                    now_i64,
                )
            }

            "mine.getPageInfo" => {
                let mut page_ids = Vec::new();
                match req.args.first() {
                    Some(Value::Array { dense, assoc }) => {
                        for v in dense.iter().chain(assoc.iter().map(|(_, v)| v)) {
                            if let Some(id) = v
                                .as_i64()
                                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                                .filter(|&id| id > 0)
                            {
                                page_ids.push(id);
                            }
                        }
                    }
                    Some(v) => {
                        if let Some(id) = v
                            .as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                            .filter(|&id| id > 0)
                        {
                            page_ids.push(id);
                        }
                    }
                    None => {}
                }
                if page_ids.is_empty() {
                    page_ids.push(1001);
                }
                let assoc = page_ids
                    .into_iter()
                    .map(|id| (id.to_string(), Value::empty_array()))
                    .collect();
                Self::ok_reply(
                    req,
                    session,
                    Value::Array {
                        dense: Vec::new(),
                        assoc,
                    },
                    now_i64,
                )
            }

            "mine.getTechInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("capture_time", Value::Int(0)),
                    ("opened_tech", Value::empty_array()),
                ]),
                now_i64,
            ),

            "guildarmy.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    (
                        "user",
                        Value::map([
                            ("score", Value::Int(0)),
                            ("stop_num", Value::Int(0)),
                            ("va_score_reward", Value::empty_array()),
                        ]),
                    ),
                    ("army", Value::empty_array()),
                ]),
                now_i64,
            ),

            "celebration.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    (
                        "user",
                        Value::dense_array(vec![Value::map([
                            ("va_reward", Value::empty_array()),
                            ("va_world", Value::empty_array()),
                            ("weight", Value::Int(0)),
                            ("end_time", u64_to_amf3(now_ts + 7 * 86_400)),
                        ])]),
                    ),
                    (
                        "world",
                        Value::dense_array(vec![Value::map([("weight", Value::Int(0))])]),
                    ),
                ]),
                now_i64,
            ),

            "activityFestivalFireworks.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("va_firework_exchange", Value::empty_array()),
                    ("va_unrecv", Value::empty_array()),
                    ("va_firework_set", Value::empty_array()),
                    ("recv_times", Value::Int(0)),
                    ("start_time", u64_to_amf3(now_ts.saturating_sub(86_400))),
                    ("end_time", u64_to_amf3(now_ts + 7 * 86_400)),
                ]),
                now_i64,
            ),

            "worldarena.getWorldArenaState" => Self::ok_reply(
                req,
                session,
                Value::map([("isClose", Value::Bool(true))]),
                now_i64,
            ),

            "worldarena.getWorldArenaInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("isClose", Value::Bool(true)),
                    ("stage", Value::String("before_signup".into())),
                    ("atk_num", Value::Int(10)),
                    ("last_recover_time", u64_to_amf3(now_ts)),
                    ("silver_reset_num", Value::Int(0)),
                    ("last_silver_reset_time", u64_to_amf3(now_ts)),
                    (
                        "extra",
                        Value::map([
                            ("player", Value::empty_array()),
                            ("topPlayer", Value::empty_array()),
                        ]),
                    ),
                ]),
                now_i64,
            ),

            "book.getAllData" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("va_tids", Value::empty_array()),
                    ("va_progress", Value::empty_array()),
                    ("reset_count", Value::Int(0)),
                ]),
                now_i64,
            ),

            "book.getBaseData" => Self::ok_reply(
                req,
                session,
                Value::map([("va_tids", Value::empty_array())]),
                now_i64,
            ),

            "passcity.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("max_no_kill_layer", Value::Int(0)),
                    ("max_layer", Value::Int(0)),
                    ("begin_layer", Value::Int(0)),
                    ("now_layer", Value::Int(0)),
                    ("stage", Value::Int(2)),
                    ("attack_num", Value::Int(0)),
                    ("recover_num", Value::Int(0)),
                    ("recover_num_free", Value::Int(0)),
                    ("buy_attack_num", Value::Int(0)),
                    ("elite_attack_num", Value::Int(0)),
                    ("elite_buy_attack_num", Value::Int(0)),
                    ("elite_max_layer", Value::Int(0)),
                    ("elite_cur_layer", Value::Int(0)),
                    ("end_layer", Value::Int(0)),
                    ("va_list", Value::empty_array()),
                    ("va_position", Value::empty_array()),
                    (
                        "va_team",
                        Value::map([("arrHero", Value::empty_array())]),
                    ),
                    ("va_box", Value::empty_array()),
                ]),
                now_i64,
            ),

            "heroLegend.getInfo" | "survival.getInfo" | "happyLottery.getInfo" => {
                Self::ok_reply(req, session, Value::empty_array(), now_i64)
            }

            "heroLegendCopy.getList" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("buy_num", Value::Int(0)),
                    ("left_num", Value::Int(3)),
                    ("attack_num", Value::Int(0)),
                    ("copyData", Value::empty_array()),
                ]),
                now_i64,
            ),

            "worldTrinity.getNoticeInfo" => Self::ok_reply(
                req,
                session,
                Value::map([("haveTeam", Value::Bool(false))]),
                now_i64,
            ),

            "worldRank.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("ret", Value::String("no".into())),
                    ("score", Value::Int(0)),
                    ("max_score", Value::Int(0)),
                    ("reward_time", Value::Int(0)),
                    ("inner_rank", Value::Int(0)),
                    ("cross_rank", Value::Int(0)),
                    ("point", Value::Int(0)),
                    ("is_skip", Value::Int(0)),
                ]),
                now_i64,
            ),

            "starSoul.getStarSoul" => Self::ok_reply(
                req,
                session,
                Value::dense_array(vec![
                    Value::empty_array(),
                    Value::empty_array(),
                    Value::map([("reset_num", Value::Int(0))]),
                ]),
                now_i64,
            ),

            "worldperson.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("stage", Value::String("cult".into())),
                    ("topList", Value::empty_array()),
                ]),
                now_i64,
            ),

            "godarmMonster.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("total_count", Value::Int(0)),
                    ("max_layer", Value::Int(0)),
                    ("buy_count", Value::Int(0)),
                    ("attack_count", Value::Int(0)),
                    ("last_layer", Value::Int(0)),
                ]),
                now_i64,
            ),

            "contest.getContestInfo" => Self::ok_reply(
                req,
                session,
                Value::map([("ret", Value::String("data_empty".into()))]),
                now_i64,
            ),

            "worldMine.getMyInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("teamId", Value::Int(0)),
                    ("selfInfo", Value::empty_array()),
                ]),
                now_i64,
            ),

            "animalCopy.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("reset_num", Value::Int(0)),
                    ("challenge_num", Value::Int(0)),
                    ("pass_layer", Value::Int(0)),
                    ("cur_layer", Value::Int(1)),
                    ("cur_pos", Value::Int(0)),
                    ("challenge_buy_num", Value::Int(0)),
                    ("va_box", Value::empty_array()),
                    ("is_skip", Value::Int(0)),
                ]),
                now_i64,
            ),

            "trialRoad.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("errCode", Value::String("ok".into())),
                    ("begin_time", u64_to_amf3(now_ts.saturating_sub(86_400))),
                    ("score", Value::Int(0)),
                    ("last_score", Value::Int(0)),
                    ("hp", Value::Int(3)),
                    ("attack_time", Value::Int(0)),
                    ("refresh_enemy_time", Value::Int(0)),
                    ("refresh_free_num", Value::Int(0)),
                    ("repel_free_num", Value::Int(0)),
                    ("repel_pay_num", Value::Int(0)),
                    ("va_map", Value::empty_array()),
                    (
                        "va_task",
                        Value::map([
                            ("typeData", Value::empty_array()),
                            ("rewardData", Value::empty_array()),
                        ]),
                    ),
                ]),
                now_i64,
            ),

            "brochureCopy.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("isOpen", Value::Bool(true)),
                    ("challenge_num", Value::Int(3)),
                    ("progress", Value::Int(1)),
                    ("score", Value::Int(0)),
                    ("hero_gift", Value::empty_array()),
                    ("star_coin", Value::Int(0)),
                    ("buy_num", Value::Int(0)),
                    ("sweep_data", Value::empty_array()),
                ]),
                now_i64,
            ),

            "activityDiagramsWheel.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    (
                        "stage_one",
                        Value::map([("box_data", Value::empty_array())]),
                    ),
                    ("stage_two", Value::map([("exchange_items", Value::Int(0))])),
                ]),
                now_i64,
            ),

            "activityMonsterNian.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("va_copy", Value::empty_array()),
                    ("left_num", Value::Int(0)),
                ]),
                now_i64,
            ),

            "activity3KCelebration.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("taskData", Value::empty_array()),
                    ("rechargeData", Value::empty_array()),
                    ("exchangeData", Value::empty_array()),
                    ("resetNum", Value::Int(0)),
                    ("signIn", Value::Bool(false)),
                    ("score", Value::Int(0)),
                    ("chestIndex", Value::Int(0)),
                ]),
                now_i64,
            ),

            "activityBack.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([("ret", Value::Bool(false))]),
                now_i64,
            ),

            "activityFestivalCeremony.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("score_num", Value::Int(0)),
                    ("recharge_num", Value::Int(0)),
                    ("dt_score_time", Value::Int(0)),
                    ("va_score", Value::empty_array()),
                    ("va_recharge", Value::empty_array()),
                ]),
                now_i64,
            ),

            "activitySaveGoldExchange.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("gold_num", Value::Int(0)),
                    ("score", Value::Int(0)),
                    ("ticket", Value::Int(0)),
                    (
                        "va_data",
                        Value::map([
                            ("task", Value::empty_array()),
                            ("goods", Value::empty_array()),
                            ("reward", Value::empty_array()),
                        ]),
                    ),
                ]),
                now_i64,
            ),



            "armHouse.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("exp", Value::Int(0)),
                    ("rank", Value::Int(0)),
                    ("todayExp", Value::Int(0)),
                ]),
                now_i64,
            ),

            "twinsBattle.getBaseInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("is_open", Value::Bool(false)),
                    ("bHaveTeam", Value::Bool(false)),
                    ("tasks", Value::empty_array()),
                ]),
                now_i64,
            ),

            "furnacesTreasures.getInfo" | "greatSeal.getInfo" => {
                Self::ok_reply(req, session, Value::empty_array(), now_i64)
            }

            "ploy.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("ploys", Value::empty_array()),
                    ("slot", Value::empty_array()),
                ]),
                now_i64,
            ),

            "crossServerRobGrain.getInfo" => Self::ok_reply(
                req,
                session,
                Value::map([
                    ("cross_guild_uid", Value::Int(0)),
                    ("cross_guild_position", Value::Int(0)),
                    ("new_cart_quality", Value::empty_array()),
                    ("self_cart", Value::empty_array()),
                    ("group_cart", Value::empty_array()),
                    ("fast_cart", Value::empty_array()),
                    ("last_refresh_time", Value::Int(0)),
                    ("last_rob_time", Value::Int(0)),
                    ("recharge_info", Value::map([("1", Value::Int(0))])),
                    ("self_refresh_num", Value::Int(0)),
                    ("multiple_refresh_num", Value::Int(0)),
                    ("refresh", Value::Int(0)),
                    ("self_trans_num", Value::Int(1)),
                    ("group_trans_num", Value::Int(1)),
                    ("fast_self_trans_num", Value::Int(1)),
                    ("fast_group_trans_num", Value::Int(1)),
                    ("goon_num", Value::Int(2)),
                    ("passenger_num", Value::Int(2)),
                    ("loot_num", Value::Int(2)),
                    ("help_loot_num", Value::Int(2)),
                    ("treasure_group_trans_num", Value::Int(0)),
                    ("treasure_passenger_num", Value::Int(0)),
                    ("treasure_cart", Value::empty_array()),
                    ("passenger_treasure_cart", Value::empty_array()),
                    ("card_end_time", Value::Int(0)),
                    ("card_daily_reward", Value::Bool(false)),
                ]),
                now_i64,
            ),

            "top.get" => {
                let tab = req
                    .args
                    .first()
                    .and_then(Value::as_str)
                    .unwrap_or("fight_force_max");
                let self_profile = guard.store.get_player(uid).cloned();
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);
                let ret_val = self.bxh_snapshot.build_top_get_reply(
                    tab,
                    self_profile.as_ref(),
                    &local_profiles,
                );
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "top.getWorldFightForceRank" => {
                let self_profile = guard.store.get_player(uid).cloned();
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);
                let ret_val = self.bxh_snapshot.build_world_fight_force_reply(
                    self_profile.as_ref(),
                    &local_profiles,
                );
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            "top.getUserInfo" => {
                let target_uid = if req.args.len() >= 3 {
                    req.args
                        .get(2)
                        .and_then(Value::as_i64)
                        .or_else(|| req.args.first().and_then(Value::as_i64))
                } else {
                    req.args.first().and_then(Value::as_i64)
                }
                .filter(|&n| n >= 0)
                .unwrap_or(0) as u64;
                let resolved_uid = if target_uid == 0 {
                    req.args
                        .get(1)
                        .and_then(Value::as_str)
                        .and_then(|pid_s| {
                            self.bxh_snapshot.find_uid_by_pid(pid_s).or_else(|| {
                                Self::collect_all_persisted_profiles(&guard.store)
                                    .into_iter()
                                    .find(|p| p.pid == pid_s)
                                    .map(|p| p.uid)
                            })
                        })
                        .unwrap_or(uid)
                } else {
                    target_uid
                };
                if let Some(info) = self.bxh_snapshot.get_user_info(resolved_uid) {
                    return Self::ok_reply(req, session, info, now_i64);
                }
                if let Some(p) = guard.store.get_player(resolved_uid) {
                    let ret_val = Value::map([
                        ("uid", u64_to_amf3(p.uid)),
                        ("pid", Value::String(p.pid.clone())),
                        ("server_id", Value::Int(p.server_id as i32)),
                        ("uname", Value::String(p.uname.clone())),
                        ("level", Value::Int(p.level as i32)),
                        ("vip", Value::Int(p.vip as i32)),
                        ("fight_force", u64_to_amf3(p.fc)),
                        ("utid", Value::Int(p.utid as i32)),
                        ("htid", Value::Int(p.utid as i32)),
                        ("dress_id", Value::Int(p.dress_id as i32)),
                        ("avatar_id", Value::Int(p.avatar_id as i32)),
                        ("guild_id", u64_to_amf3(p.guild_id)),
                    ]);
                    return Self::ok_reply(req, session, ret_val, now_i64);
                }
                Self::ok_reply(req, session, Value::empty_array(), now_i64)
            }

            "top.getWorldCopyStarRank" => {
                let offset = req.args.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
                let limit = req
                    .args
                    .get(1)
                    .and_then(Value::as_i64)
                    .unwrap_or(100)
                    .clamp(1, 100) as usize;
                let self_profile = guard.store.get_player(uid).cloned();
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);
                let mut rows: Vec<(PlayerProfile, u32, u32, u32)> = local_profiles
                    .into_iter()
                    .map(|p| {
                        let (stars, chap, stage) =
                            guard.gameplay.copy.player_copy_star_summary(p.uid, req_is_tm);
                        (p, stars, chap, stage)
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    b.1.cmp(&a.1)
                        .then_with(|| b.0.fc.cmp(&a.0.fc))
                        .then_with(|| b.0.level.cmp(&a.0.level))
                });

                let mut rank_obj = BTreeMap::new();
                let mut self_entry: Option<PlayerJson> = None;
                for (idx, (p, stars, chap, stage)) in rows.into_iter().enumerate() {
                    let r = (idx + 1) as u32;
                    let mut entry = build_self_rank_entry(&p, Some(r));
                    if let PlayerJson::Object(ref mut m) = entry {
                        m.insert("star_normal".to_string(), PlayerJson::from(stars));
                        m.insert("normal".to_string(), PlayerJson::from(chap));
                        m.insert("normal_id".to_string(), PlayerJson::from(stage));
                    }
                    if p.uid == uid {
                        self_entry = Some(entry.clone());
                    }
                    if idx >= offset && rank_obj.len() < limit {
                        rank_obj.insert(r.to_string(), entry);
                    }
                }
                let self_json = self_entry.unwrap_or_else(|| {
                    self_profile
                        .as_ref()
                        .map(|p| build_self_rank_entry(p, Some(1)))
                        .unwrap_or_else(PlayerJson::empty_object)
                });
                let mut out = BTreeMap::new();
                out.insert("rank".to_string(), PlayerJson::Object(rank_obj));
                out.insert("self".to_string(), self_json);
                Self::ok_reply(req, session, player_json_to_amf3(&PlayerJson::Object(out)), now_i64)
            }

            "top.getWorldDotaLayerRank" => {
                let offset = req.args.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
                let limit = req
                    .args
                    .get(1)
                    .and_then(Value::as_i64)
                    .unwrap_or(100)
                    .clamp(1, 100) as usize;
                let self_profile = guard.store.get_player(uid).cloned();
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);
                let mut rows: Vec<(PlayerProfile, u32)> = local_profiles
                    .into_iter()
                    .map(|p| {
                        let layer = guard.gameplay.dota_tower.max_normal_layer(p.uid);
                        (p, layer)
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    b.1.cmp(&a.1)
                        .then_with(|| b.0.fc.cmp(&a.0.fc))
                        .then_with(|| b.0.level.cmp(&a.0.level))
                });

                let mut rank_obj = BTreeMap::new();
                let mut self_entry: Option<PlayerJson> = None;
                for (idx, (p, layer)) in rows.into_iter().enumerate() {
                    let r = (idx + 1) as u32;
                    let mut entry = build_self_rank_entry(&p, Some(r));
                    if let PlayerJson::Object(ref mut m) = entry {
                        m.insert("normal_layer".to_string(), PlayerJson::from(layer));
                        m.insert("max_layer".to_string(), PlayerJson::from(layer));
                    }
                    if p.uid == uid {
                        self_entry = Some(entry.clone());
                    }
                    if idx >= offset && rank_obj.len() < limit {
                        rank_obj.insert(r.to_string(), entry);
                    }
                }
                let self_json = self_entry.unwrap_or_else(|| {
                    self_profile
                        .as_ref()
                        .map(|p| build_self_rank_entry(p, Some(1)))
                        .unwrap_or_else(PlayerJson::empty_object)
                });
                let mut out = BTreeMap::new();
                out.insert("rank".to_string(), PlayerJson::Object(rank_obj));
                out.insert("self".to_string(), self_json);
                Self::ok_reply(req, session, player_json_to_amf3(&PlayerJson::Object(out)), now_i64)
            }

            "top.getTMCrossGuildFightForceRank" => {
                let offset = req.args.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
                let limit = req
                    .args
                    .get(1)
                    .and_then(Value::as_i64)
                    .unwrap_or(20)
                    .clamp(1, 100) as usize;
                let self_profile = guard.store.get_player(uid).cloned();
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);

                let mut by_guild: BTreeMap<u64, (String, u32, u64, u32, u32)> = BTreeMap::new();
                for p in &local_profiles {
                    let (gid, gname, lv, icon, sid) =
                        if let Some(cg) = guard.gameplay.cross_guild.get_guild_for_player(p.uid) {
                            (
                                cg.guild_id,
                                cg.guild_name.clone(),
                                cg.guild_level,
                                cg.guild_icon,
                                cg.leader_serverid,
                            )
                        } else {
                            let gid = if p.cross_guild_id > 0 {
                                p.cross_guild_id
                            } else if p.guild_id > 0 {
                                p.guild_id
                            } else {
                                10_000 + (p.uid % 10_000)
                            };
                            (gid, format!("Quân Đoàn {}", p.uname), 5u32, 1u32, p.server_id)
                        };
                    let entry = by_guild
                        .entry(gid)
                        .or_insert_with(|| (gname, lv, 0u64, sid, icon));
                    entry.2 = entry.2.saturating_add(p.fc);
                }
                if by_guild.is_empty() {
                    let sid = self_profile.as_ref().map_or(2_900_161, |p| p.server_id);
                    by_guild.insert(
                        10_001,
                        ("Quân Đoàn Thời Không".to_string(), 5, 500_000, sid, 1),
                    );
                }

                let mut guild_rows: Vec<(u64, String, u32, u64, u32, u32)> = by_guild
                    .into_iter()
                    .map(|(gid, (name, lv, fc, sid, icon))| (gid, name, lv, fc, sid, icon))
                    .collect();
                guild_rows.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));

                let my_gid = self_profile.as_ref().map_or(0, |p| {
                    guard
                        .gameplay
                        .cross_guild
                        .get_guild_for_player(p.uid)
                        .map(|g| g.guild_id)
                        .unwrap_or_else(|| {
                            if p.cross_guild_id > 0 {
                                p.cross_guild_id
                            } else if p.guild_id > 0 {
                                p.guild_id
                            } else {
                                10_000 + (p.uid % 10_000)
                            }
                        })
                });

                let build_guild_row = |rank_num: u32,
                                       gid: u64,
                                       name: &str,
                                       lv: u32,
                                       fc: u64,
                                       sid: u32,
                                       icon: u32|
                 -> PlayerJson {
                    let mut m = BTreeMap::new();
                    m.insert("rank".to_string(), PlayerJson::from(rank_num));
                    m.insert("guild_id".to_string(), PlayerJson::from(gid));
                    m.insert("cross_guild_id".to_string(), PlayerJson::from(gid));
                    m.insert("guild_name".to_string(), PlayerJson::from(name.to_string()));
                    m.insert("guild_level".to_string(), PlayerJson::from(lv));
                    m.insert("guild_fight_force".to_string(), PlayerJson::from(fc));
                    m.insert("fight_force".to_string(), PlayerJson::from(fc));
                    m.insert("guild_icon".to_string(), PlayerJson::from(icon.max(1)));
                    m.insert("server_id".to_string(), PlayerJson::from(sid));
                    m.insert("guild_sid".to_string(), PlayerJson::from(sid));
                    m.insert("uid".to_string(), PlayerJson::from(gid));
                    m.insert("uname".to_string(), PlayerJson::from(name.to_string()));
                    m.insert("level".to_string(), PlayerJson::from(lv));
                    m.insert("utid".to_string(), PlayerJson::from(1u32));
                    m.insert("htid".to_string(), PlayerJson::from(1u32));
                    m.insert("quality".to_string(), PlayerJson::from(5u32));
                    m.insert("dress_id".to_string(), PlayerJson::from(1u32));
                    m.insert("avatar_id".to_string(), PlayerJson::from(0u32));
                    m.insert("title_id".to_string(), PlayerJson::from(0u32));
                    m.insert("praised_num".to_string(), PlayerJson::from(0u32));
                    PlayerJson::Object(m)
                };

                let mut rank_obj = BTreeMap::new();
                let mut self_entry: Option<PlayerJson> = None;
                for (idx, (gid, name, lv, fc, sid, icon)) in guild_rows.into_iter().enumerate() {
                    let r = (idx + 1) as u32;
                    let row = build_guild_row(r, gid, &name, lv, fc, sid, icon);
                    if gid == my_gid {
                        self_entry = Some(row.clone());
                    }
                    if idx >= offset && rank_obj.len() < limit {
                        rank_obj.insert(r.to_string(), row);
                    }
                }
                let self_json = self_entry.unwrap_or_else(|| {
                    let sid = self_profile.as_ref().map_or(2_900_161, |p| p.server_id);
                    let fc = self_profile.as_ref().map_or(0, |p| p.fc);
                    let gname = self_profile
                        .as_ref()
                        .map_or_else(|| "".to_string(), |p| format!("Quân Đoàn {}", p.uname));
                    build_guild_row(0, my_gid, &gname, 1, fc, sid, 1)
                });
                let mut out = BTreeMap::new();
                out.insert("rank".to_string(), PlayerJson::Object(rank_obj));
                out.insert("self".to_string(), self_json);
                Self::ok_reply(req, session, player_json_to_amf3(&PlayerJson::Object(out)), now_i64)
            }

            "top.getFormation" | "top.getFullPlatFormation" | "top.getWorldFormation" => {
                let mut resolved_uid: Option<u64> =
                    req.args.get(2).and_then(Value::as_i64).filter(|&n| n > 0).map(|n| n as u64);
                let mut resolved_pid: Option<String> = None;
                if let Some(a1) = req.args.get(1) {
                    if let Some(s) = a1.as_str() {
                        resolved_pid = Some(s.to_string());
                    } else if let Some(n) = a1.as_i64().filter(|&n| n > 0) {
                        resolved_uid.get_or_insert(n as u64);
                    }
                }
                if resolved_uid.is_none() {
                    if let Some(a0) = req.args.first().and_then(Value::as_i64).filter(|&n| n > 0) {
                        if req.args.len() == 1 {
                            resolved_uid = Some(a0 as u64);
                        }
                    }
                }

                let target_sid = req
                    .args
                    .first()
                    .and_then(Value::as_i64)
                    .and_then(|n| u32::try_from(n).ok());
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);
                let matched_local = resolved_uid
                    .and_then(|id| guard.store.get_player(id).cloned())
                    .or_else(|| {
                        resolved_pid.as_ref().and_then(|pid| {
                            local_profiles
                                .iter()
                                .find(|p| p.pid == *pid && target_sid.is_none_or(|s| p.server_id == s))
                                .or_else(|| local_profiles.iter().find(|p| p.pid == *pid))
                                .cloned()
                        })
                    });

                if let Some(prof) = matched_local {
                    let ret_val = player_json_to_amf3(&prof.to_vnsg2_other_position_info());
                    return Self::ok_reply(req, session, ret_val, now_i64);
                }

                let snap_uid = resolved_uid.or_else(|| {
                    resolved_pid
                        .as_deref()
                        .and_then(|pid| self.bxh_snapshot.find_uid_by_pid(pid))
                });
                if let Some(suid) = snap_uid {
                    if let Some(snap_form) = self.bxh_snapshot.get_other_formation(suid) {
                        return Self::ok_reply(req, session, snap_form, now_i64);
                    }
                }

                let target_key = resolved_uid
                    .map(|id| id.to_string())
                    .or(resolved_pid)
                    .unwrap_or_else(|| uid.to_string());
                let fallback_dto = guard.gameplay.arena.build_other_formation_dto(
                    &target_key,
                    &guard.gameplay.players[&uid],
                    &guard.gameplay.players,
                );
                Self::ok_reply(req, session, dto_to_amf3(&fallback_dto, true), now_i64)
            }

            "top.getGuildPresidentInfo" | "top.getCrossGuildPresidentInfo" => {
                let target_gid = req
                    .args
                    .get(1)
                    .or_else(|| req.args.first())
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0)
                    .unwrap_or(0) as u64;
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);
                let cg_opt = guard.gameplay.cross_guild.all_guilds().get(&target_gid);
                let leader_profile = cg_opt
                    .and_then(|cg| guard.store.get_player(cg.leader_uid).cloned())
                    .or_else(|| {
                        if cg_opt.is_some() {
                            None
                        } else {
                            local_profiles
                                .iter()
                                .find(|p| {
                                    let gid = if p.cross_guild_id > 0 {
                                        p.cross_guild_id
                                    } else if p.guild_id > 0 {
                                        p.guild_id
                                    } else {
                                        10_000 + (p.uid % 10_000)
                                    };
                                    target_gid > 0 && gid == target_gid
                                })
                                .cloned()
                        }
                    });

                let (leader_uid_resolved, entry_opt): (u64, Option<PlayerJson>) =
                    if let Some(p) = leader_profile {
                        let mut entry = build_self_rank_entry(&p, Some(1));
                        if let PlayerJson::Object(ref mut m) = entry {
                            m.insert(
                                "fight_force_max".to_string(),
                                PlayerJson::from(p.fight_force_max.max(p.fc)),
                            );
                        }
                        (p.uid, Some(entry))
                    } else if let Some(cg) = cg_opt {
                        let ff = cg
                            .members
                            .get(&cg.leader_uid)
                            .map_or(500_000, |m| m.fight_force);
                        let mut m = BTreeMap::new();
                        m.insert("rank".to_string(), PlayerJson::from(1u32));
                        m.insert("uid".to_string(), PlayerJson::from(cg.leader_uid));
                        m.insert("pid".to_string(), PlayerJson::from(cg.leader_pid.clone()));
                        m.insert(
                            "server_id".to_string(),
                            PlayerJson::from(cg.leader_serverid),
                        );
                        m.insert("uname".to_string(), PlayerJson::from(cg.leader_name.clone()));
                        m.insert("utid".to_string(), PlayerJson::from(cg.leader_utid.max(1)));
                        m.insert("htid".to_string(), PlayerJson::from(cg.leader_utid.max(1)));
                        m.insert("level".to_string(), PlayerJson::from(cg.leader_level.max(1)));
                        m.insert("vip".to_string(), PlayerJson::from(0u32));
                        m.insert("fight_force".to_string(), PlayerJson::from(ff));
                        m.insert("fight_force_max".to_string(), PlayerJson::from(ff));
                        m.insert("quality".to_string(), PlayerJson::from(5u32));
                        m.insert("dress_id".to_string(), PlayerJson::from(1u32));
                        m.insert("avatar_id".to_string(), PlayerJson::from(0u32));
                        m.insert("title_id".to_string(), PlayerJson::from(0u32));
                        m.insert("praised_num".to_string(), PlayerJson::from(0u32));
                        m.insert("guild_id".to_string(), PlayerJson::from(cg.guild_id));
                        m.insert("cross_guild_id".to_string(), PlayerJson::from(cg.guild_id));
                        m.insert("guild_name".to_string(), PlayerJson::from(cg.guild_name.clone()));
                        (cg.leader_uid, Some(PlayerJson::Object(m)))
                    } else if let Some(p) = guard.store.get_player(uid).cloned() {
                        let mut entry = build_self_rank_entry(&p, Some(1));
                        if let PlayerJson::Object(ref mut m) = entry {
                            m.insert(
                                "fight_force_max".to_string(),
                                PlayerJson::from(p.fight_force_max.max(p.fc)),
                            );
                        }
                        (p.uid, Some(entry))
                    } else {
                        (0, None)
                    };

                if let Some(entry) = entry_opt {
                    let payload = if norm_world_method == "top.getGuildPresidentInfo" {
                        // `RanklistProxy.lua:1079-1081` & `860-862` (`onSendGetGuildLeaderInfo`)
                        // iterate `for uid, tab in pairs(ret) do data = tab end`!
                        let mut outer = BTreeMap::new();
                        outer.insert(leader_uid_resolved.to_string(), entry);
                        player_json_to_amf3(&PlayerJson::Object(outer))
                    } else {
                        // `SuperMapProxy.lua:66-70` & `onSendGetPassGuildLeaderInfo` expect flat user map
                        player_json_to_amf3(&entry)
                    };
                    return Self::ok_reply(req, session, payload, now_i64);
                }
                Self::ok_reply(req, session, Value::empty_array(), now_i64)
            }

            "imperialcity.getImperialCityHost"
            | "imperialcity.getEnterInfo"
            | "crossGuildWar.getHostInfo" => {
                let is_super_map = norm_world_method == "crossGuildWar.getHostInfo";
                let pid_for_grant = session
                    .authenticated_pid
                    .clone()
                    .or_else(|| guard.store.get_player(uid).map(|p| p.pid.clone()))
                    .unwrap_or_default();
                guard.secondary_grants.retain(|g| now_ts <= g.expires_at);
                if !pid_for_grant.is_empty() {
                    guard.secondary_grants.push(SecondaryGatewayGrant {
                        uid,
                        pid: pid_for_grant,
                        is_super_map,
                        token: session.session_token.clone(),
                        expires_at: now_ts.saturating_add(60),
                    });
                }
                let host = if self.config.public_host.is_empty() {
                    "127.0.0.1"
                } else {
                    self.config.public_host.as_str()
                };
                let dto = TownRoomManager::imperial_city_host_dto(
                    host,
                    self.tcp_port(),
                    &session.session_token,
                );
                Self::ok_reply(req, session, dto_to_amf3(&dto, true), now_i64)
            }

            "top.getSelf" => {
                let tab = req
                    .args
                    .first()
                    .and_then(Value::as_str)
                    .unwrap_or("fight_force_max");
                let self_profile = guard.store.get_player(uid).cloned();
                let local_profiles = Self::collect_all_persisted_profiles(&guard.store);
                let full = self.bxh_snapshot.build_top_get_reply(
                    tab,
                    self_profile.as_ref(),
                    &local_profiles,
                );
                let ret_val = full
                    .get_field("self")
                    .cloned()
                    .unwrap_or_else(Value::empty_array);
                Self::ok_reply(req, session, ret_val, now_i64)
            }

            _ => {
                // Route all Town, Chat/GM, Mail, Reward, Raffle, Shop, Copy/Battle, Arena, Sign & Online RPCs!
                let gp_req = to_gameplay_request(req);
                let outcome = guard.gameplay.dispatch(uid, &gp_req, now_ts);

                if outcome.response.err == "unsupported_method" {
                    if self.config.strict_rpc {
                        return Self::err_reply(req, "unsupported_method", now_i64);
                    }
                    return Self::ok_reply(req, session, Value::empty_array(), now_i64);
                }

                // Persist state changes back to `PlayerStore` (CRC32 WAL + atomic player JSON)
                if outcome.response.err == "ok" {
                    let mut dirty_uids: BTreeSet<u64> =
                        outcome.peer_pushes.iter().map(|(u, _)| *u).collect();
                    dirty_uids.insert(uid);
                    if is_mutating_cross_guild_method(&norm_world_method) {
                        let cg_json =
                            dto_to_player_json(&guard.gameplay.cross_guild.export_world_state());
                        let _ = guard.store.save_cross_guild_state(now_ts, cg_json);
                        let changed_uids: Vec<u64> = guard
                            .gameplay
                            .players
                            .iter()
                            .filter_map(|(&pu, gp)| {
                                let stored_cg =
                                    guard.store.get_player(pu).map_or(0, |p| p.cross_guild_id);
                                (gp.cross_guild_id != stored_cg).then_some(pu)
                            })
                            .collect();
                        dirty_uids.extend(changed_uids);
                    }
                    for dirty_uid in dirty_uids {
                        let WorldInner {
                            ref mut store,
                            ref gameplay,
                            ..
                        } = *guard;
                        if let Some(gp_state) = gameplay.players.get(&dirty_uid).cloned() {
                            let copy_prog = dto_to_player_json(
                                &gameplay.copy.export_player_progress(dirty_uid),
                            );
                            let raffle_opt = gameplay.raffle.export_state(dirty_uid);
                            let pid_opt = store.get_player(dirty_uid).map(|p| p.pid.clone());
                            let _ = store.mutate_player(dirty_uid, now_ts, |profile| {
                                sync_gameplay_back_to_profile(&gp_state, profile, now_ts);
                                if let PlayerJson::Object(cp_map) = copy_prog {
                                    profile.copy_progress = cp_map;
                                }
                                if let Some(ref rst) = raffle_opt {
                                    export_raffle_state_to_profile(rst, profile);
                                }
                                export_gameplay_engines_to_profile(
                                    gameplay,
                                    dirty_uid,
                                    profile,
                                );
                                Ok(())
                            });
                            if let Some(ref pid) = pid_opt {
                                self.refresh_mapi_roles(&guard.store, pid);
                            }
                        }
                    }
                }

                let main_env = if outcome.response.err == "ok" {
                    S2cEnvelope::ok_response(
                        &req.callback_name,
                        dto_to_amf3(&outcome.response.ret, true),
                    )
                } else {
                    S2cEnvelope::error_response(&req.callback_name, outcome.response.err)
                }
                .with_token(session.session_token.clone())
                .with_time(now_i64);

                let converted_pushes: Vec<S2cEnvelope> = outcome
                    .client_pushes
                    .into_iter()
                    .map(|cp| {
                        S2cEnvelope::push(cp.callback_name, dto_to_amf3(&cp.ret, true))
                            .with_time(cp.time as i64)
                    })
                    .collect();
                let caller_envelopes = assemble_ordered_caller_envelopes(main_env, converted_pushes);

                let peer_envelopes = outcome
                    .peer_pushes
                    .into_iter()
                    .map(|(target_uid, pp)| {
                        (
                            target_uid,
                            S2cEnvelope::push(pp.callback_name, dto_to_amf3(&pp.ret, true))
                                .with_time(pp.time as i64),
                        )
                    })
                    .collect();

                HandledRpc {
                    caller_envelopes,
                    peer_envelopes,
                }
            }
        }
    }

    fn refresh_mapi_roles(&self, store: &PlayerStore, pid: &str) {
        if let Some(acc) = store.get_account(pid) {
            let mut roles = Vec::new();
            for (gid, &uid) in &acc.characters {
                if let Some(p) = store.get_player(uid) {
                    roles.push(RoleSummary {
                        uid: p.uid,
                        uname: p.uname.clone(),
                        level: p.level,
                        quality: 6,
                        groupid: gid.clone(),
                        groupname: format!("S161.Võ Xương ({gid})"),
                        maintainflag: 0,
                        vip: p.vip,
                    });
                }
            }
            self.mapi.set_roles_for_pid(pid.to_string(), roles);
        }
    }

    fn ok_reply(
        req: &gserver_protocol::RpcRequest,
        session: &ConnectionSession,
        ret: Value,
        now_i64: i64,
    ) -> HandledRpc {
        let mut env = S2cEnvelope::ok_response(&req.callback_name, ret).with_time(now_i64);
        if !session.session_token.is_empty() {
            env = env.with_token(session.session_token.clone());
        }
        HandledRpc {
            caller_envelopes: vec![env],
            peer_envelopes: Vec::new(),
        }
    }

    fn err_reply(req: &gserver_protocol::RpcRequest, code: &str, now_i64: i64) -> HandledRpc {
        HandledRpc {
            caller_envelopes: vec![
                S2cEnvelope::error_response(&req.callback_name, code).with_time(now_i64)
            ],
            peer_envelopes: Vec::new(),
        }
    }
}

/// Orders S2C caller envelopes per **B-09** & **B-12**:
/// - Pre-response pushes (`re.[tm]Hero.new`, `[tm]Bag.update`, `sc.recruitment.addnum`, etc.) are sent **BEFORE** `main_env`
///   so `HerosData` & `BagData` have newly created `hid`s/`item_id`s populated before Lua `callback(ret.ret, args)` runs!
/// - Post-response pushes (`[tm]User.updateUser`) are sent **AFTER** `main_env` so `SpendManager` / callbacks never double-apply Gold/Copper!
fn assemble_ordered_caller_envelopes(
    main_env: S2cEnvelope,
    pushes: Vec<S2cEnvelope>,
) -> Vec<S2cEnvelope> {
    let mut out = Vec::with_capacity(1 + pushes.len());
    let mut post_pushes = Vec::new();
    for p in pushes {
        if matches!(
            p.callback_name.as_deref(),
            Some(
                "user.updateUser"
                    | "tmUser.updateUser"
                    | "dailyDiscount.normalUpdate"
                    | "tmDailyDiscount.normalUpdate"
                    | "dailyDiscount.preBuyUpdate"
                    | "tmDailyDiscount.preBuyUpdate"
                    | "activityDailyRecharge2.update"
                    | "tmActivityDailyRecharge2.update"
                    | "activityQuarter.update"
                    | "tmActivityQuarter.update"
                    | "re.monthCard.updateCardInfo"
                    | "tmRe.monthCard.updateCardInfo"
                    | "activityWeekly.update"
                    | "tmActivityWeekly.update"
                    | "activityMonthly.update"
                    | "tmActivityMonthly.update"
                    | "activityBeauty.update"
                    | "tmActivityBeauty.update"
                    | "activityActiveTaskShop.pushNormalPay"
                    | "tmActivityActiveTaskShop.pushNormalPay"
                    | "activity8Years.pushNormalPay"
                    | "tmActivity8Years.pushNormalPay"
                    | "activityBattlePass.pushNormalPay"
                    | "multipleFunds.buy"
                    | "tmMultipleFunds.buy"
                    | "voucher.recharge"
                    | "re.crossGuildWar.buyUpdate"
                    | "re.tmCrossGuildWar.buyUpdate"
                    | "timeMachine.pushNormalPay"
            )
        ) {
            post_pushes.push(p);
        } else {
            out.push(p);
        }
    }
    out.push(main_env);
    out.extend(post_pushes);
    out
}

fn is_allowed_secondary_rpc(norm_method: &str) -> bool {
    norm_method.starts_with("imperialcity.")
        || norm_method.starts_with("town.")
        || norm_method.starts_with("barrage.")
        || norm_method.starts_with("crossGuildWar.")
        || norm_method.starts_with("guildWar.")
        || norm_method.starts_with("royalcity.")
        || norm_method.starts_with("formation.getOther")
        || norm_method.starts_with("chat.")
}

fn is_mutating_cross_guild_method(norm_method: &str) -> bool {
    matches!(
        norm_method,
        "crossGuild.applyGuild"
            | "crossGuild.cancelApply"
            | "crossGuild.createGuild"
            | "crossGuild.sign"
            | "crossGuild.quitGuild"
            | "crossGuild.dismiss"
            | "crossGuild.agreeApply"
            | "crossGuild.refuseApply"
            | "crossGuild.refuseAllApply"
            | "crossGuild.kickMember"
            | "crossGuild.setMemberType"
            | "crossGuild.transPresident"
            | "crossGuild.impeach"
            | "crossGuild.modifyPost"
            | "crossGuild.modifySlogan"
            | "crossGuild.modifyName"
            | "crossGuild.modifyPassWd"
            | "crossGuild.modifyQQ"
            | "crossGuild.modifyIcon"
            | "crossGuild.contribute"
            | "crossGuild.getReward"
            | "crossGuildTech.levelUp"
    )
}

fn gp_register_and_role(
    profile: &PlayerProfile,
    data_store: &GameDataStore,
    gameplay: &mut GameplayEngine,
    roles_by_pid: &mut HashMap<String, Vec<RoleSummary>>,
    import_cross_guild: bool,
) {
    gameplay.register_player(profile_to_gameplay_state_with_store(
        profile,
        Some(data_store),
    ));
    if let Some(raffle_st) = import_raffle_state_from_profile(profile) {
        gameplay.raffle.import_state(profile.uid, raffle_st);
    }
    if !profile.copy_progress.is_empty() {
        let cp_dto = player_json_to_dto(&PlayerJson::Object(profile.copy_progress.clone()));
        gameplay.copy.import_player_progress(profile.uid, &cp_dto);
    }
    import_gameplay_engines_from_profile_with_options(gameplay, profile, import_cross_guild);
    roles_by_pid
        .entry(profile.pid.clone())
        .or_default()
        .push(RoleSummary {
            uid: profile.uid,
            uname: profile.uname.clone(),
            level: profile.level,
            quality: 6,
            groupid: profile.group_id.clone(),
            groupname: format!("S161.Võ Xương ({})", profile.group_id),
            maintainflag: 0,
            vip: profile.vip,
        });
}

fn amf3_to_player_json(val: &Value) -> PlayerJson {
    match val {
        Value::Undefined | Value::Null => PlayerJson::Null,
        Value::Bool(b) => PlayerJson::Bool(*b),
        Value::Int(i) => PlayerJson::Int(i64::from(*i)),
        Value::Double(d) => {
            if d.fract() == 0.0 && *d >= 0.0 && *d <= (u64::MAX as f64) {
                PlayerJson::UInt(*d as u64)
            } else {
                PlayerJson::Float(*d)
            }
        }
        Value::String(s) => PlayerJson::Str(s.clone()),
        Value::ByteString(b) | Value::ByteArray(b) | Value::Xml(b) | Value::XmlDoc(b) => {
            PlayerJson::Str(String::from_utf8_lossy(b).into_owned())
        }
        Value::Date(ms) => PlayerJson::Float(*ms),
        Value::Array { dense, assoc } => {
            if assoc.is_empty() {
                PlayerJson::Array(dense.iter().map(amf3_to_player_json).collect())
            } else {
                let mut m = BTreeMap::new();
                for (i, v) in dense.iter().enumerate() {
                    m.insert((i + 1).to_string(), amf3_to_player_json(v));
                }
                for (k, v) in assoc {
                    m.insert(k.clone(), amf3_to_player_json(v));
                }
                PlayerJson::Object(m)
            }
        }
        Value::Object(obj) => {
            let mut m = BTreeMap::new();
            for (k, v) in obj.iter() {
                m.insert(k.to_string(), amf3_to_player_json(v));
            }
            PlayerJson::Object(m)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gserver_http::ServerConfig as HttpMapiConfig;
    use gserver_protocol::RpcRequest;

    #[test]
    fn user_get_user_excludes_hero_position_map_and_hero_partner_map() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "gserver_world_get_user_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("create temp test dir");

        let cfg = DaemonConfig {
            data_dir: tmp_dir.clone(),
            verify_tickets: false,
            ..DaemonConfig::default()
        };
        let mapi = Arc::new(MapiService::new(HttpMapiConfig::default()));
        let world = ServerWorld::open(cfg, mapi).expect("open ServerWorld");

        let mut session = ConnectionSession::default();
        let login = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "user.login",
                2,
                vec![Value::map([
                    ("pid", Value::String("pid_userdata_932".into())),
                    ("serverID", Value::String("game2900161".into())),
                ])],
                "0",
            ),
        );
        assert_eq!(login.caller_envelopes[0].err, "ok");

        let tok = session.session_token.clone();
        let create = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "user.createUser",
                3,
                vec![Value::Int(1), Value::String("UserDataGuard".into())],
                tok.as_str(),
            ),
        );
        assert_eq!(create.caller_envelopes[0].err, "ok");

        let before = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id("user.getUserBeforLogin", 4, vec![], tok.as_str()),
        );
        let uid = before.caller_envelopes[0]
            .ret
            .get_field("uid")
            .and_then(Value::as_i64)
            .expect("created uid");

        let ulogin = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "user.userLogin",
                5,
                vec![Value::Int(uid as i32)],
                tok.as_str(),
            ),
        );
        assert_eq!(ulogin.caller_envelopes[0].ret.as_str(), Some("ok"));

        let get_user = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id("user.getUser", 6, vec![], tok.as_str()),
        );
        assert_eq!(get_user.caller_envelopes[0].err, "ok");
        let ret = &get_user.caller_envelopes[0].ret;
        assert_eq!(ret.get_field("uid").and_then(Value::as_i64), Some(uid));
        assert!(
            ret.get_field("hero_position_map").is_none(),
            "user.getUser must not contain hero_position_map (clobbers UserData:initConfig integer keys at UserData.lua:931-932)"
        );
        assert!(
            ret.get_field("hero_partner_map").is_none(),
            "user.getUser must not contain hero_partner_map (client-side UserData:initConfig table)"
        );

        let gm_lv = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "chat.sendWorld",
                7,
                vec![Value::Int(1), Value::String("/level 55".into())],
                tok.as_str(),
            ),
        );
        for env in &gm_lv.caller_envelopes {
            assert!(
                env.ret.get_field("hero_position_map").is_none(),
                "push {:?} must not contain hero_position_map",
                env.callback_name
            );
            assert!(
                env.ret.get_field("hero_partner_map").is_none(),
                "push {:?} must not contain hero_partner_map",
                env.callback_name
            );
        }

        drop(world);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn server_world_copy_arena_and_skill_level_up_use_authentic_hero_skills() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "gserver_world_hero_skills_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("create temp test dir");

        let cfg = DaemonConfig {
            data_dir: tmp_dir.clone(),
            verify_tickets: false,
            ..DaemonConfig::default()
        };
        let mapi = Arc::new(MapiService::new(HttpMapiConfig::default()));
        let world = ServerWorld::open(cfg, mapi).expect("open ServerWorld");

        let mut session = ConnectionSession::default();
        let _ = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "user.login",
                1,
                vec![Value::map([
                    ("pid", Value::String("pid_skill_e2e".into())),
                    ("serverID", Value::String("game2900161".into())),
                ])],
                "0",
            ),
        );
        let tok = session.session_token.clone();
        let _ = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "user.createUser",
                2,
                vec![Value::Int(2), Value::String("ChuaCongNu".into())],
                tok.as_str(),
            ),
        );
        let before = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id("user.getUserBeforLogin", 3, vec![], tok.as_str()),
        );
        let uid = before.caller_envelopes[0]
            .ret
            .get_field("uid")
            .and_then(Value::as_i64)
            .unwrap();
        let _ = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "user.userLogin",
                4,
                vec![Value::Int(uid as i32)],
                tok.as_str(),
            ),
        );

        // `hero.skillLevelUp` with omitted skill_id defaults to hero's authentic `com_atk` (not 1001!)
        let heroes_ret = world
            .handle_rpc(
                &mut session,
                &RpcRequest::with_seq_id("hero.getAllHeroes", 5, vec![], tok.as_str()),
            )
            .caller_envelopes[0]
            .ret
            .clone();
        let mut zhaoyun_hid = 0i32;
        if let Value::Object(ref map) = heroes_ret {
            for (_k, v) in map.iter() {
                if v.get_field("htid").and_then(Value::as_i64) == Some(201) {
                    zhaoyun_hid = v.get_field("hid").and_then(Value::as_i64).unwrap() as i32;
                }
            }
        }
        assert!(
            zhaoyun_hid > 0,
            "DaemonConfig::default grants starter Triệu Vân (htid=201)"
        );

        let sk_up = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "hero.skillLevelUp",
                6,
                vec![Value::Int(zhaoyun_hid)],
                tok.as_str(),
            ),
        );
        assert_eq!(sk_up.caller_envelopes[0].err, "ok");

        let heroes_after = world
            .handle_rpc(
                &mut session,
                &RpcRequest::with_seq_id("hero.getAllHeroes", 7, vec![], tok.as_str()),
            )
            .caller_envelopes[0]
            .ret
            .clone();
        let zy_dto = heroes_after
            .get_field(&zhaoyun_hid.to_string())
            .expect("Triệu Vân DTO");
        if let Some(Value::Array { dense, .. }) = zy_dto.get_field("talent") {
            assert_eq!(dense, &vec![Value::Int(20102)]);
        } else {
            panic!("expected talent array with authentic com_atk 20102");
        }

        // `copy.attack` over ServerWorld emits authentic `arrSkill` for Nữ Chủ Tướng (104/103), Triệu Vân (20102/20101), Điêu Thuyền (40602/40601)
        let atk = world.handle_rpc(
            &mut session,
            &RpcRequest::with_seq_id(
                "copy.attack",
                8,
                vec![Value::Int(1001), Value::Int(100101)],
                tok.as_str(),
            ),
        );
        assert_eq!(atk.caller_envelopes[0].err, "ok");
        let arr_hero = atk.caller_envelopes[0]
            .ret
            .get_field("battleInfo")
            .and_then(|b| b.get_field("arrTeam1"))
            .and_then(|t| match t {
                Value::Array { dense, .. } => dense.first(),
                other => other.get_field("1"),
            })
            .and_then(|t| t.get_field("arrHero"))
            .expect("copy.attack arrTeam1[0].arrHero");
        for (slot_key, exp_htid, exp_com, exp_angry) in [
            ("1", 2, 104, 103),
            ("2", 201, 20102, 20101),
            ("3", 406, 40602, 40601),
        ] {
            let u = arr_hero.get_field(slot_key).expect("deployed hero unit");
            assert_eq!(u.get_field("htid").and_then(Value::as_i64), Some(exp_htid));
            if let Some(Value::Array { dense, .. }) = u.get_field("arrSkill") {
                if let (
                    Some(Value::Array { dense: s0, .. }),
                    Some(Value::Array { dense: s1, .. }),
                ) = (dense.first(), dense.get(1))
                {
                    assert_eq!(s0.first().and_then(Value::as_i64), Some(exp_com));
                    assert_eq!(s1.first().and_then(Value::as_i64), Some(exp_angry));
                } else {
                    panic!("invalid nested arrSkill entries");
                }
            } else {
                panic!("missing arrSkill array");
            }
        }

        // CB-7: copy.getCopy(1002) must NOT synthesize fake va_copy['100201'] (`normal_star=3, pass=1`)
        let copy_1001 = world
            .handle_rpc(
                &mut session,
                &RpcRequest::with_seq_id("copy.getCopy", 9, vec![Value::Int(1001)], tok.as_str()),
            )
            .caller_envelopes[0]
            .ret
            .clone();
        assert!(copy_1001
            .get_field("va_copy")
            .and_then(|v| v.get_field("100101"))
            .is_some());

        let copy_1002 = world
            .handle_rpc(
                &mut session,
                &RpcRequest::with_seq_id("copy.getCopy", 10, vec![Value::Int(1002)], tok.as_str()),
            )
            .caller_envelopes[0]
            .ret
            .clone();
        assert!(
            copy_1002
                .get_field("va_copy")
                .and_then(|v| v.get_field("100201"))
                .is_none(),
            "locked chapter 1002 must not synthesize fake va_copy['100201']"
        );

        // CG-3: 9 Lv100+ MainLoading bootstrap RPCs succeed with authentic Lua parseData shapes
        for (idx, method) in [
            "armHouse.getInfo",
            "twinsBattle.getBaseInfo",
            "furnacesTreasures.getInfo",
            "crossServerRobGrain.getInfo",
            "ploy.getInfo",
            "greatSeal.getInfo",
            "tmPloy.getInfo",
            "tmCrossServerRobGrain.getInfo",
            "tmGreatSeal.getInfo",
        ]
        .iter()
        .enumerate()
        {
            let env = world
                .handle_rpc(
                    &mut session,
                    &RpcRequest::with_seq_id(*method, 20 + idx as u64, vec![], tok.as_str()),
                )
                .caller_envelopes[0]
                .clone();
            assert_eq!(env.err, "ok", "{method} failed");
        }

        drop(world);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
