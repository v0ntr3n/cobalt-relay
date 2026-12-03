//! Unified stateful RPC router (`GameplayEngine`) wiring together Player, Town/ImperialCity,
//! Chat/GM, Mail/Reward Center, Shop/Tavern & Secondary Raffles, PvE Copy/Dungeons/WorldBoss/Rebel,
//! Arena (`arena.*` & `timeMachineArena.*`), and Sign/Online/DailyTask/Achievement/EatChicken modules.

use std::collections::BTreeMap;

use crate::battle_copy::{
    AchievementEngine, ArenaEngine, AwakeCopyEngine, BabelTowerEngine, CopyCampaignEngine,
    DailyCopyEngine, DailyTaskEngine, DevilCopyEngine, DiscoverEngine, DotaTowerEngine,
    EatChickenService, EliteCopyEngine, FindBackEngine, HeroBookEngine, SignAndOnlineService,
    SoaringCopyEngine, SuperMapEngine, SuperMapTaskEngine, TmProgressEngine, TmTreasureBoxEngine,
    WorldBossAndRebelEngine,
};
use crate::chat_gm::{ChatChannel, ChatMsgType, ChatService};
use crate::cross_guild::CrossGuildEngine;
use crate::mail::MailAndRewardCenter;
use crate::player::PlayerState;
use crate::protocol::{rpc, DtoValue, PushPacket, RpcRequest, RpcResponse};
use crate::shop_pub::{
    ActivityDiscountShopEngine, BabelTowerShopEngine, RafflePool, SecondaryRaffleHub, ShopEngine,
    TavernRaffleEngine, TimeMachineTraderEngine,
};
use crate::town::TownRoomManager;

/// Outcome of routing a single client `RpcRequest` through `GameplayEngine`.
#[derive(Debug, Clone)]
pub struct DispatchOutcome {
    pub response: RpcResponse,
    /// Asynchronous pushes queued for the calling client (`user.updateUser`, `bag.update`, `re.hero.new`, etc.).
    pub client_pushes: Vec<PushPacket>,
    /// Asynchronous pushes queued for other connected players `(target_uid, PushPacket)`.
    pub peer_pushes: Vec<(u64, PushPacket)>,
}

/// Complete server-side gameplay coordinator for GServer (`vnsg2` + `game_TM`).
#[derive(Debug, Clone)]
pub struct GameplayEngine {
    pub players: BTreeMap<u64, PlayerState>,
    pub town: TownRoomManager,
    pub chat: ChatService,
    pub mail_center: MailAndRewardCenter,
    pub raffle: TavernRaffleEngine,
    pub secondary_raffle: SecondaryRaffleHub,
    pub shop: ShopEngine,
    pub trader_shop: TimeMachineTraderEngine,
    pub babel_shop: BabelTowerShopEngine,
    pub activity_shop: ActivityDiscountShopEngine,
    pub copy: CopyCampaignEngine,
    pub daily_copy: DailyCopyEngine,
    pub babel_tower: BabelTowerEngine,
    pub dota_tower: DotaTowerEngine,
    pub awake_copy: AwakeCopyEngine,
    pub world_boss_rebel: WorldBossAndRebelEngine,
    pub discover: DiscoverEngine,
    pub devil_copy: DevilCopyEngine,
    pub soaring_copy: SoaringCopyEngine,
    pub arena: ArenaEngine,
    pub sign_online: SignAndOnlineService,
    pub daily_task: DailyTaskEngine,
    pub achievements: AchievementEngine,
    pub eat_chicken: EatChickenService,
    pub find_back: FindBackEngine,
    pub tm_progress: TmProgressEngine,
    pub tm_treasure_box: TmTreasureBoxEngine,
    pub hero_book: HeroBookEngine,
    pub super_map_tasks: SuperMapTaskEngine,
    pub super_map: SuperMapEngine,
    pub cross_guild: CrossGuildEngine,
    pub bound_tcp_port: u16,
}

impl Default for GameplayEngine {
    fn default() -> Self {
        Self::new(0x564E_5347_325F_3351)
    }
}

/// Rewrites Base-mode S2C push callback names into `game_TM` (`consts_TM/NetConst.lua`) push names
/// when a `tm*` / `timeMachine*` RPC triggered the mutation.
pub fn rewrite_push_for_tm(pkt: &mut PushPacket) {
    if let Some(rest) = pkt.callback_name.strip_prefix("guildWar.") {
        pkt.callback_name = format!("tmGuildWar.{rest}");
        return;
    }
    if let Some(rest) = pkt.callback_name.strip_prefix("re.crossGuild.") {
        pkt.callback_name = format!("re.tmCrossGuild.{rest}");
        return;
    }
    let mapped = match pkt.callback_name.as_str() {
        "user.updateUser" => Some("tmUser.updateUser"),
        "bag.update" => Some("tmBag.update"),
        "re.hero.new" => Some("re.tmHero.new"),
        "re.mail.newMail" => Some("tmRe.mail.newMail"),
        "re.reward.new" => Some("re.tmReward.new"),
        "shop.open" => Some("tmShop.open"),
        "sc.recruitment.addnum" => Some("tmSc.recruitment.addnum"),
        "re.arena.dataRefresh" => Some("tmRe.arena.dataRefresh"),
        _ => None,
    };
    if let Some(target) = mapped {
        pkt.callback_name = target.to_owned();
    }
}

/// Returns `(canonical_method, is_tm)` for `tm*` / `timeMachine*` gameplay RPCs, preserving
/// explicit TM methods (`tmMail.*`, `tmReward.*`, `timeMachineCopy.*`, `timeMachineArena.*`,
/// `timeMachineTrader.*`, `tmChat.sendCrossGuild`, `tmChat.getCrossGuildLastMsgs`) that have
/// dedicated TM state handlers.
fn normalize_gameplay_method(method: &str) -> (String, bool) {
    if method.starts_with("timeMachine") {
        // Normalize `timeMachineCopy_daily.*` -> `copy_daily.*` while keeping `is_tm = true`
        if let Some(rest) = method.strip_prefix("timeMachineCopy_daily.") {
            return (format!("copy_daily.{rest}"), true);
        }
        return (method.to_owned(), true);
    }
    // Normalize `tmCopyDaily.*` -> `copy_daily.*` while keeping `is_tm = true`
    if let Some(rest) = method.strip_prefix("tmCopyDaily.") {
        return (format!("copy_daily.{rest}"), true);
    }
    if matches!(
        method,
        "tmChat.sendCrossGuild" | "tmChat.getCrossGuildLastMsgs"
    ) {
        return (method.to_owned(), true);
    }
    if method.starts_with("tmMail.")
        || method.starts_with("tmReward.")
        || method.starts_with("tmArena.")
    {
        return (method.to_owned(), true);
    }
    if let Some(rest) = method.strip_prefix("tm") {
        let mut chars = rest.chars();
        if let Some(first) = chars.next() {
            if first.is_ascii_uppercase() {
                let mut norm = String::with_capacity(rest.len());
                norm.push(first.to_ascii_lowercase());
                norm.push_str(chars.as_str());
                return (norm, true);
            }
        }
    }
    (method.to_owned(), false)
}

fn dto_to_key_string(val: Option<&DtoValue>) -> String {
    match val {
        Some(DtoValue::Str(s)) => s.clone(),
        Some(DtoValue::Int(n)) => n.to_string(),
        Some(DtoValue::Float(f)) => (*f as i64).to_string(),
        _ => String::new(),
    }
}

fn dto_to_u32_vec(val: Option<&DtoValue>) -> Vec<u32> {
    match val {
        Some(DtoValue::Array(arr)) => arr.iter().filter_map(DtoValue::as_u32).collect(),
        Some(DtoValue::Map(m)) => m.values().filter_map(DtoValue::as_u32).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn parse_optional_positive_dto_u32(
    val: Option<&DtoValue>,
    err_code: &'static str,
) -> Result<Option<u32>, &'static str> {
    let Some(v) = val else {
        return Ok(None);
    };
    if matches!(v, DtoValue::Null) {
        return Ok(None);
    }
    let parsed = match v {
        DtoValue::Int(n) => Some(*n),
        DtoValue::Float(d) if d.is_finite() && d.fract() == 0.0 && (*d as i64 as f64) == *d => {
            Some(*d as i64)
        }
        DtoValue::Str(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(n) if n > 0 => u32::try_from(n).map(Some).map_err(|_| err_code),
        _ => Err(err_code),
    }
}

pub(crate) fn parse_optional_nonneg_dto_u32(
    val: Option<&DtoValue>,
    err_code: &'static str,
) -> Result<Option<u32>, &'static str> {
    let Some(v) = val else {
        return Ok(None);
    };
    if matches!(v, DtoValue::Null) {
        return Ok(None);
    }
    let parsed = match v {
        DtoValue::Int(n) => Some(*n),
        DtoValue::Float(d) if d.is_finite() && d.fract() == 0.0 && (*d as i64 as f64) == *d => {
            Some(*d as i64)
        }
        DtoValue::Str(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(n) if n >= 0 => u32::try_from(n).map(Some).map_err(|_| err_code),
        _ => Err(err_code),
    }
}

pub(crate) fn parse_optional_positive_dto_u64(
    val: Option<&DtoValue>,
    err_code: &'static str,
) -> Result<Option<u64>, &'static str> {
    let Some(v) = val else {
        return Ok(None);
    };
    if matches!(v, DtoValue::Null) {
        return Ok(None);
    }
    let parsed = match v {
        DtoValue::Int(n) => Some(*n),
        DtoValue::Float(d) if d.is_finite() && d.fract() == 0.0 && (*d as i64 as f64) == *d => {
            Some(*d as i64)
        }
        DtoValue::Str(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(n) if n > 0 => Ok(Some(n as u64)),
        _ => Err(err_code),
    }
}

pub(crate) fn parse_optional_nonneg_dto_u64(
    val: Option<&DtoValue>,
    err_code: &'static str,
) -> Result<Option<u64>, &'static str> {
    let Some(v) = val else {
        return Ok(None);
    };
    if matches!(v, DtoValue::Null) {
        return Ok(None);
    }
    let parsed = match v {
        DtoValue::Int(n) => Some(*n),
        DtoValue::Float(d) if d.is_finite() && d.fract() == 0.0 && (*d as i64 as f64) == *d => {
            Some(*d as i64)
        }
        DtoValue::Str(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(n) if n >= 0 => Ok(Some(n as u64)),
        _ => Err(err_code),
    }
}

fn parse_positive_id_arg_or_default(val: Option<&DtoValue>, default: u32) -> u32 {
    match val {
        None => default,
        Some(v) => parse_optional_positive_dto_u32(Some(v), "")
            .ok()
            .flatten()
            .unwrap_or(0),
    }
}

fn parse_nonneg_u32_or_default(val: Option<&DtoValue>, default: u32) -> u32 {
    match val {
        None => default,
        Some(DtoValue::Int(n)) if *n >= 0 => u32::try_from(*n).unwrap_or(u32::MAX),
        Some(DtoValue::Float(d))
            if d.is_finite() && d.fract() == 0.0 && *d >= 0.0 && (*d as i64 as f64) == *d =>
        {
            u32::try_from(*d as i64).unwrap_or(u32::MAX)
        }
        Some(DtoValue::Str(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&n| n >= 0)
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
            .unwrap_or(u32::MAX),
        _ => u32::MAX,
    }
}

fn parse_pos_and_count(req: &RpcRequest, default_count: u32) -> Result<(u32, u32), &'static str> {
    if let Some(z) = req.arg_zero() {
        let pos = parse_optional_nonneg_dto_u32(Some(z), "invalid_raffle_pos")?.unwrap_or(0);
        let cnt = match parse_optional_positive_dto_u32(req.arg_at_lua0(1), "invalid_raffle_num")? {
            Some(n) if n == 1 || n == 10 => n,
            Some(_) => return Err("invalid_raffle_num"),
            None => default_count,
        };
        Ok((pos, cnt))
    } else if req.args.len() == 1
        && parse_optional_nonneg_dto_u32(req.args.first(), "invalid_raffle_pos")? == Some(10)
    {
        // Legacy 1-arg 10x Red draw (`args = [10]`); real Lua `RaffleProxy` sends `pos` in `{0, 1}`.
        Ok((0, 10))
    } else {
        let pos =
            parse_optional_nonneg_dto_u32(req.args.first(), "invalid_raffle_pos")?.unwrap_or(0);
        let cnt = match parse_optional_positive_dto_u32(req.args.get(1), "invalid_raffle_num")? {
            Some(n) if n == 1 || n == 10 => n,
            Some(_) => return Err("invalid_raffle_num"),
            None => default_count,
        };
        Ok((pos, cnt))
    }
}

impl GameplayEngine {
    pub fn new(rng_seed: u64) -> Self {
        Self {
            players: BTreeMap::new(),
            town: TownRoomManager::new(),
            chat: ChatService::new(),
            mail_center: MailAndRewardCenter::new(),
            raffle: TavernRaffleEngine::new(rng_seed),
            secondary_raffle: SecondaryRaffleHub::new(rng_seed ^ 0xA5A5_5A5A_F0F0_0F0F),
            shop: ShopEngine::new(),
            trader_shop: TimeMachineTraderEngine::new(),
            babel_shop: BabelTowerShopEngine::new(),
            activity_shop: ActivityDiscountShopEngine::new(),
            copy: CopyCampaignEngine::new(),
            daily_copy: DailyCopyEngine::default(),
            babel_tower: BabelTowerEngine::default(),
            dota_tower: DotaTowerEngine::default(),
            awake_copy: AwakeCopyEngine::default(),
            world_boss_rebel: WorldBossAndRebelEngine::new(),
            discover: DiscoverEngine::default(),
            devil_copy: DevilCopyEngine::default(),
            soaring_copy: SoaringCopyEngine::default(),
            arena: ArenaEngine::new(),
            sign_online: SignAndOnlineService::default(),
            daily_task: DailyTaskEngine::default(),
            achievements: AchievementEngine::default(),
            eat_chicken: EatChickenService::default(),
            find_back: FindBackEngine::default(),
            tm_progress: TmProgressEngine::new(),
            tm_treasure_box: TmTreasureBoxEngine::new(),
            hero_book: HeroBookEngine::new(),
            super_map_tasks: SuperMapTaskEngine::new(),
            super_map: SuperMapEngine::new(),
            cross_guild: CrossGuildEngine::new(),
            bound_tcp_port: 9001,
        }
    }

    pub fn set_bound_tcp_port(&mut self, port: u16) {
        if port > 0 {
            self.bound_tcp_port = port;
        }
    }

    pub fn register_player(&mut self, player: PlayerState) {
        self.players.insert(player.uid, player);
    }

    /// Dispatches any supported `vnsg2` or `game_TM` gameplay RPC method for `uid`.
    pub fn dispatch(&mut self, uid: u64, req: &RpcRequest, now_ts: u64) -> DispatchOutcome {
        if let Some(player) = self.players.get_mut(&uid) {
            player.tick_stamina_recovery(now_ts);
        } else {
            return DispatchOutcome {
                response: RpcResponse::error(req, "user_not_found", now_ts),
                client_pushes: Vec::new(),
                peer_pushes: Vec::new(),
            };
        }

        let (norm_method, is_tm) = normalize_gameplay_method(&req.method);
        let m = norm_method.as_str();

        let mut client_pushes = Vec::new();
        let mut peer_pushes = Vec::new();

        // Check SecondaryRaffleHub first (`godarmRaffle.*`, `heroLegendRaffle.*`, `activity*Recruit.*`, `raffleArm.*`)
        let synthesized_named_args;
        let sec_args: &[DtoValue] = if req.args.is_empty() && !req.named_args.is_empty() {
            synthesized_named_args = vec![DtoValue::map(req.named_args.iter().cloned())];
            &synthesized_named_args[..]
        } else {
            &req.args[..]
        };

        let sec_res = {
            let player = self.players.get_mut(&uid).unwrap();
            self.secondary_raffle
                .dispatch_rpc(&req.method, sec_args, player, now_ts)
                .or_else(|| self.secondary_raffle.dispatch_rpc(m, sec_args, player, now_ts))
        };

        let res: Result<DtoValue, &'static str> = if let Some(sr) = sec_res {
            sr.map(|(ret, pushes)| {
                client_pushes.extend(pushes);
                ret
            })
        } else {
            (|| -> Result<DtoValue, &'static str> {
                match m {
                // --- User, Bag, Hero & Formation ---
                rpc::USER_GET_USER => Ok(self.players[&uid].to_user_dto()),
                rpc::BAG_INFO => Ok(self.players[&uid].bag.to_bag_info_dto()),
                rpc::HERO_GET_ALL => Ok(self.players[&uid].roster.to_all_heroes_dto()),
                rpc::FORMATION_GET_POSITION_INFO => {
                    Ok(self.players[&uid].roster.to_formation_position_info_dto())
                }

                // --- Town, City, RoyalCity, ImperialCity & Castle ---
                rpc::CITY_ENTER => {
                    let town_id = parse_optional_positive_dto_u32(req.args.first(), "invalid_town_id")?
                        .unwrap_or(1);
                    let x = req
                        .args
                        .get(1)
                        .and_then(DtoValue::as_i64)
                        .map(|v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                    let y = req
                        .args
                        .get(2)
                        .and_then(DtoValue::as_i64)
                        .map(|v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                    self.town
                        .enter_town(&self.players[&uid], town_id, x, y, now_ts)
                        .map(|(ret, bcasts)| {
                            peer_pushes.extend(bcasts);
                            ret
                        })
                }
                rpc::CITY_ENTER_SHADOW_INFO => {
                    let town_id = parse_optional_positive_dto_u32(req.args.first(), "invalid_town_id")?
                        .unwrap_or(1);
                    Ok(self.town.enter_shadow_info(&self.players[&uid], town_id))
                }
                rpc::ROYALCITY_ENTER | "royalcity.enter" => {
                    let x = req
                        .args
                        .first()
                        .and_then(DtoValue::as_i64)
                        .map(|v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                    let y = req
                        .args
                        .get(1)
                        .and_then(DtoValue::as_i64)
                        .map(|v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                    self.town
                        .enter_town(&self.players[&uid], 999, x, y, now_ts)
                        .map(|(ret, bcasts)| {
                            peer_pushes.extend(bcasts);
                            ret
                        })
                }
                rpc::IMPERIALCITY_HOST | "imperialcity.getEnterInfo" => Ok(TownRoomManager::imperial_city_host_dto(
                    "127.0.0.1",
                    self.bound_tcp_port,
                    &req.token,
                )),
                rpc::IMPERIALCITY_LOGIN => Ok(TownRoomManager::imperial_city_login_dto(
                    uid,
                    &self.players[&uid].server_id,
                )),
                rpc::CITY_LEAVE | rpc::ROYALCITY_LEAVE | "royalcity.leave" => {
                    let (ret, bcasts) = self.town.leave_town(uid, now_ts);
                    peer_pushes.extend(bcasts);
                    Ok(ret)
                }
                rpc::CITY_GET_ENTER_LIST => Ok(self.town.get_enter_list(uid)),
                rpc::TOWN_MOVE | rpc::ROYALCITY_MOVE | "royalcity.move" => {
                    let x = req
                        .args
                        .first()
                        .and_then(DtoValue::as_i64)
                        .map_or(100, |v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                    let y = req
                        .args
                        .get(1)
                        .and_then(DtoValue::as_i64)
                        .map_or(100, |v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                    self.town.move_player(uid, x, y, now_ts).map(|(ret, bcasts)| {
                        peer_pushes.extend(bcasts);
                        ret
                    })
                }
                rpc::CASTLE_GET_INFO
                | rpc::HALL_GET_INFO
                | rpc::MARKET_GET_INFO
                | rpc::WORKSHOP_GET_INFO
                | rpc::SMITHY_GET_INFO => Ok(TownRoomManager::castle_building_info_dto(m)),

                // --- Chat & In-Game GM Slash Commands ---
                rpc::CHAT_SEND_WORLD
                | rpc::CHAT_SEND_GUILD
                | rpc::CHAT_SEND_CROSS_GUILD
                | rpc::CHAT_SEND_CROSS_TEAM
                | rpc::CHAT_SEND_COUNTRY
                | rpc::TM_CHAT_SEND_CROSS_GUILD => {
                    let channel = match m {
                        rpc::CHAT_SEND_GUILD => ChatChannel::Guild,
                        rpc::CHAT_SEND_CROSS_GUILD => ChatChannel::CrossGuild,
                        rpc::CHAT_SEND_CROSS_TEAM => ChatChannel::CrossTeam,
                        rpc::CHAT_SEND_COUNTRY => ChatChannel::Country,
                        rpc::TM_CHAT_SEND_CROSS_GUILD => ChatChannel::TimeMachine,
                        _ if is_tm => ChatChannel::TimeMachine,
                        _ => ChatChannel::World,
                    };
                    let msg_type = req
                        .args
                        .first()
                        .and_then(DtoValue::as_i64)
                        .map_or(ChatMsgType::Normal, ChatMsgType::from_i64);
                    let text = req
                        .args
                        .get(1)
                        .and_then(DtoValue::as_str)
                        .or_else(|| req.args.first().and_then(DtoValue::as_str))
                        .unwrap_or("");
                    let online_uids: Vec<u64> = self.players.keys().copied().collect();
                    let mut sender = self.players.remove(&uid).unwrap();
                    let (ret, sp, pp) = self.chat.send_channel_message(
                        channel,
                        msg_type,
                        text,
                        &mut sender,
                        &online_uids,
                        &mut self.mail_center,
                        &mut self.town,
                        now_ts,
                    );
                    self.players.insert(uid, sender);
                    client_pushes.extend(sp);
                    peer_pushes.extend(pp);
                    Ok(ret)
                }
                rpc::CHAT_SEND_PERSONAL => {
                    let target_name = req.args.first().and_then(DtoValue::as_str).unwrap_or("");
                    let msg_type = req
                        .args
                        .get(1)
                        .and_then(DtoValue::as_i64)
                        .map_or(ChatMsgType::Normal, ChatMsgType::from_i64);
                    let text = req.args.get(2).and_then(DtoValue::as_str).unwrap_or("");

                    if text.trim_start().starts_with('/') && self.players[&uid].gm_enabled {
                        let online_uids: Vec<u64> = self.players.keys().copied().collect();
                        let mut sender = self.players.remove(&uid).unwrap();
                        let (ret, sp, pp) = self.chat.send_channel_message(
                            ChatChannel::Private,
                            msg_type,
                            text,
                            &mut sender,
                            &online_uids,
                            &mut self.mail_center,
                            &mut self.town,
                            now_ts,
                        );
                        self.players.insert(uid, sender);
                        client_pushes.extend(sp);
                        peer_pushes.extend(pp);
                        Ok(ret)
                    } else {
                        let target_lookup = self
                            .players
                            .values()
                            .find(|p| p.uname == target_name)
                            .map(|p| (p.uid, p.uname.clone(), p.quality));
                        let sender = &self.players[&uid];
                        let target_ref = target_lookup
                            .as_ref()
                            .map(|(tuid, tname, tq)| (tuid, tname.as_str(), *tq));
                        let (ret, sp, pp) = self.chat.send_personal_message(
                            sender,
                            target_ref,
                            msg_type,
                            text,
                            now_ts,
                        );
                        client_pushes.extend(sp);
                        peer_pushes.extend(pp);
                        Ok(ret)
                    }
                }
                rpc::CHAT_GET_WORLD_LAST => Ok(self.chat.get_channel_last_msgs(ChatChannel::World)),
                rpc::CHAT_GET_GUILD_LAST => Ok(self.chat.get_channel_last_msgs(ChatChannel::Guild)),
                rpc::CHAT_GET_CROSS_GUILD_LAST => {
                    Ok(self.chat.get_channel_last_msgs(ChatChannel::CrossGuild))
                }
                rpc::CHAT_GET_CROSS_TEAM_LAST => {
                    Ok(self.chat.get_channel_last_msgs(ChatChannel::CrossTeam))
                }
                rpc::CHAT_GET_COUNTRY_LAST => {
                    Ok(self.chat.get_channel_last_msgs(ChatChannel::Country))
                }
                rpc::TM_CHAT_GET_CROSS_GUILD_LAST => {
                    Ok(self.chat.get_channel_last_msgs(ChatChannel::TimeMachine))
                }
                rpc::CHAT_GET_PERSONAL_LAST => Ok(self.chat.get_personal_last_msgs(uid)),
                rpc::CHAT_GET_LAST_MAIN_POP => {
                    let offset = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0) as usize;
                    let limit = req.args.get(1).and_then(DtoValue::as_u64).unwrap_or(20) as usize;
                    let raffle_pop = self.raffle.get_last_main_pop(offset, limit);
                    if raffle_pop.as_array().is_some_and(|a| !a.is_empty()) {
                        Ok(raffle_pop)
                    } else {
                        Ok(self.chat.get_last_main_pop(offset, limit))
                    }
                }

                // --- Mail & Reward Center (Base & `tmMail.*` / `tmReward.*`) ---
                rpc::MAIL_GET_LIST | "mail.getMailList" => Ok(self.mail_center.get_mail_list(uid)),
                "tmMail.getMailBoxList" | "tmMail.getMailList" => {
                    let tm_list = self.mail_center.get_tm_mail_list(uid);
                    if tm_list.as_array().is_some_and(|a| !a.is_empty()) {
                        Ok(tm_list)
                    } else {
                        Ok(self.mail_center.get_mail_list(uid))
                    }
                }
                rpc::MAIL_READ_ALL => Ok(self.mail_center.read_all_mail(uid)),
                "tmMail.readAllMail" => Ok(self.mail_center.read_all_tm_mail(uid)),
                rpc::MAIL_SEND => {
                    let target_uid = req.args.first().and_then(DtoValue::as_u64).unwrap_or(uid);
                    let subject = req.args.get(1).and_then(DtoValue::as_str).unwrap_or("Mail");
                    let content = req.args.get(2).and_then(DtoValue::as_str).unwrap_or("");
                    let (ret, pkt) = self.mail_center.send_player_mail(
                        &self.players[&uid],
                        target_uid,
                        subject,
                        content,
                        now_ts,
                    );
                    if target_uid == uid {
                        client_pushes.push(pkt);
                    } else {
                        peer_pushes.push((target_uid, pkt));
                    }
                    Ok(ret)
                }
                "tmMail.sendMail" => {
                    let target_uid = req.args.first().and_then(DtoValue::as_u64).unwrap_or(uid);
                    let subject = req.args.get(1).and_then(DtoValue::as_str).unwrap_or("Mail");
                    let content = req.args.get(2).and_then(DtoValue::as_str).unwrap_or("");
                    let (ret, pkt) = self.mail_center.send_tm_player_mail(
                        &self.players[&uid],
                        target_uid,
                        subject,
                        content,
                        now_ts,
                    );
                    if target_uid == uid {
                        client_pushes.push(pkt);
                    } else {
                        peer_pushes.push((target_uid, pkt));
                    }
                    Ok(ret)
                }
                rpc::MAIL_DRAW_ITEMS | "mail.fetchItem" => {
                    let mid = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .draw_mail_items(player, mid, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "tmMail.drawMailItems" | "tmMail.fetchItem" => {
                    let mid = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .draw_tm_mail_items(player, mid, now_ts)
                        .or_else(|e| {
                            if e == "mail_items_not_found" {
                                self.mail_center.draw_mail_items(player, mid, now_ts)
                            } else {
                                Err(e)
                            }
                        })
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::MAIL_DRAW_ALL_ITEMS | "mail.fetchAllItems" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .draw_all_mail_items(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "tmMail.drawAllMailItems" | "tmMail.fetchAllItems" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .draw_tm_all_mail_items(player, now_ts)
                        .and_then(|(tm_ret, tm_pushes)| {
                            let tm_empty = tm_ret
                                .get("drawn_mids")
                                .and_then(DtoValue::as_array)
                                .is_none_or(|a| a.is_empty());
                            if tm_empty {
                                self.mail_center.draw_all_mail_items(player, now_ts)
                            } else {
                                Ok((tm_ret, tm_pushes))
                            }
                        })
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::REWARD_GET_LIST => {
                    let offset = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0) as usize;
                    let limit = req.args.get(1).and_then(DtoValue::as_u64).unwrap_or(100) as usize;
                    Ok(self.mail_center.get_reward_list(uid, offset, limit, now_ts))
                }
                "tmReward.getRewardList" => {
                    let offset = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0) as usize;
                    let limit = req.args.get(1).and_then(DtoValue::as_u64).unwrap_or(100) as usize;
                    let tm_res = self.mail_center.get_tm_reward_list(uid, offset, limit, now_ts);
                    let has_tm = tm_res.as_array().is_some_and(|a| !a.is_empty());
                    if has_tm {
                        Ok(tm_res)
                    } else {
                        Ok(self.mail_center.get_reward_list(uid, offset, limit, now_ts))
                    }
                }
                rpc::REWARD_RECEIVE => {
                    let rid = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .receive_reward(player, rid, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "tmReward.receiveReward" => {
                    let rid = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .receive_tm_by_rid_arr(player, &[rid], now_ts)
                        .or_else(|_| self.mail_center.receive_reward(player, rid, now_ts))
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::REWARD_RECEIVE_BY_RID_ARR => {
                    let rids: Vec<u64> = req
                        .args
                        .first()
                        .and_then(DtoValue::as_array)
                        .map(|arr| arr.iter().filter_map(DtoValue::as_u64).collect())
                        .unwrap_or_default();
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .receive_by_rid_arr(player, &rids, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "tmReward.receiveByRidArr" => {
                    let rids: Vec<u64> = req
                        .args
                        .first()
                        .and_then(DtoValue::as_array)
                        .map(|arr| arr.iter().filter_map(DtoValue::as_u64).collect())
                        .unwrap_or_default();
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .receive_tm_by_rid_arr(player, &rids, now_ts)
                        .or_else(|_| self.mail_center.receive_by_rid_arr(player, &rids, now_ts))
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::REWARD_GIFT_BY_CODE | "tmReward.giftByCode" => {
                    let code = req.args.first().and_then(DtoValue::as_str).unwrap_or("");
                    let player = self.players.get_mut(&uid).unwrap();
                    self.mail_center
                        .redeem_gift_code(player, code, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }

                // --- Shops (`shop.*`, `tmShop.*`, `timeMachineTrader.*`, `babeltowerShop.*`, `limitShop.*`, `scoreShop.*`, `weekendShop.*`) ---
                rpc::SHOP_GET_INFO
                | "shop.getShopInfo"
                | "arenashop.getShopInfo"
                | "soulshop.getShopInfo"
                | "clanshop.getShopInfo"
                | "towershop.getShopInfo"
                | "mysteryshop.getShopInfo" => {
                    let default_type = match req.method.as_str() {
                        "arenashop.getShopInfo" => 2,
                        "soulshop.getShopInfo" => 3,
                        "clanshop.getShopInfo" => 5,
                        "towershop.getShopInfo" => 7,
                        "mysteryshop.getShopInfo" => 12,
                        "shop.getShopInfo" => 8,
                        _ => 1,
                    };
                    let shop_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_shop_type")?
                            .unwrap_or(default_type);
                    Ok(self.shop.get_info_ext(uid, shop_type, is_tm, now_ts))
                }
                rpc::SHOP_BUY => {
                    let shop_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_shop_type")?
                            .unwrap_or(1);
                    let goods_key = dto_to_key_string(req.args.get(1));
                    let idx =
                        parse_optional_nonneg_dto_u32(req.args.get(2), "invalid_offer_idx")?
                            .unwrap_or(1);
                    let id =
                        parse_optional_nonneg_dto_u32(req.args.get(3), "invalid_offer_id")?
                            .unwrap_or(0);
                    let buy_num =
                        parse_optional_positive_dto_u32(req.args.get(4), "invalid_buy_num")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.shop.buy_ext(
                        player,
                        shop_type,
                        is_tm,
                        &goods_key,
                        idx,
                        id,
                        buy_num,
                        now_ts,
                    );
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 4, 1, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                rpc::SHOP_REFRESH => {
                    let shop_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_shop_type")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.shop
                        .refresh_ext(player, shop_type, is_tm, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SHOP_MULTI_REFRESH => {
                    let shop_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_shop_type")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.shop
                        .multi_refresh(player, shop_type, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SHOP_QUICK_BUY => {
                    let shop_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_shop_type")?
                            .unwrap_or(1);
                    let items = dto_to_u32_vec(req.args.get(1));
                    let heroes = dto_to_u32_vec(req.args.get(2));
                    let refresh_mode =
                        parse_optional_nonneg_dto_u32(req.args.get(3), "invalid_refresh_mode")?
                            .unwrap_or(1);
                    let gold_limit =
                        parse_optional_nonneg_dto_u64(req.args.get(4), "invalid_gold_limit")?
                            .unwrap_or(500);
                    let max_refresh =
                        parse_optional_nonneg_dto_u32(req.args.get(5), "invalid_max_refresh")?
                            .unwrap_or(5);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.shop
                        .quick_buy(
                            player,
                            shop_type,
                            &items,
                            &heroes,
                            refresh_mode,
                            gold_limit,
                            max_refresh,
                            now_ts,
                        )
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SHOP_AUTO_BUY => (|| -> Result<DtoValue, &'static str> {
                    let shop_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_shop_type")?
                            .unwrap_or(1);
                    let mut quick_tb = Vec::new();
                    if let Some(DtoValue::Array(arr)) = req.args.get(1) {
                        for entry in arr {
                            if let Some(sub) = entry.as_array() {
                                let g = parse_optional_positive_dto_u32(
                                    sub.first(),
                                    "invalid_offer_idx",
                                )?
                                .unwrap_or(1);
                                let d = parse_optional_nonneg_dto_u32(
                                    sub.get(1),
                                    "invalid_offer_id",
                                )?
                                .unwrap_or(0);
                                let n = parse_optional_positive_dto_u32(sub.get(2), "invalid_buy_num")?
                                    .unwrap_or(1);
                                quick_tb.push((g, d, n));
                            }
                        }
                    }
                    let gold_limit =
                        parse_optional_nonneg_dto_u32(req.args.get(2), "invalid_gold_limit")?
                            .unwrap_or(1_000);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.shop
                        .normal_shop_auto_buy(player, shop_type, &quick_tb, gold_limit, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                })(),
                "timeMachineTrader.getInfo" | "traderShop.getInfo" => {
                    Ok(self.trader_shop.get_info(uid, now_ts))
                }
                "timeMachineTrader.buyFreeGift"
                | "traderShop.buyFreeGift"
                | "traderShop.buy" => {
                    let gift_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_trader_gift")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.trader_shop
                        .buy_free_gift(player, gift_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineTrader.recvFundReward" | "traderShop.recvFundReward" => {
                    let fund_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_fund_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.trader_shop
                        .recv_fund_reward(player, fund_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "babeltowerShop.getShopInfo" | "babeltowerShop.getInfo" => {
                    Ok(self.babel_shop.get_shop_info(uid))
                }
                "babeltowerShop.buy" | "babeltower.buy" => (|| -> Result<DtoValue, &'static str> {
                    // `babeltowerShop.buy` passes `[layer, floorIndex, goodsId, num]` or `[goodsId, num]`
                    let (goods_id, num) = if req.args.len() >= 4 {
                        (
                            parse_optional_positive_dto_u32(req.args.get(2), "invalid_goods_id")?
                                .unwrap_or(1001),
                            parse_optional_positive_dto_u32(req.args.get(3), "invalid_buy_num")?
                                .unwrap_or(1),
                        )
                    } else {
                        (
                            parse_optional_positive_dto_u32(req.args.first(), "invalid_goods_id")?
                                .unwrap_or(1001),
                            parse_optional_positive_dto_u32(req.args.get(1), "invalid_buy_num")?
                                .unwrap_or(1),
                        )
                    };
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_shop
                        .buy_floor_item(player, goods_id, num, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                })(),
                "babeltowerShop.buyGoods" => (|| -> Result<DtoValue, &'static str> {
                    let mut buy_tb = Vec::new();
                    if let Some(DtoValue::Map(map)) = req.args.first() {
                        for (k, v) in map {
                            let Ok(gid) = k.parse::<u32>() else {
                                return Err("invalid_buy_num");
                            };
                            if gid == 0 {
                                return Err("invalid_goods_id");
                            }
                            let qty = parse_optional_positive_dto_u32(Some(v), "invalid_buy_num")?
                                .ok_or("invalid_buy_num")?;
                            buy_tb.push((gid, qty));
                        }
                    } else if let Some(gid_val) = req.args.first() {
                        if let Some(gid) =
                            parse_optional_positive_dto_u32(Some(gid_val), "invalid_goods_id")?
                        {
                            let qty = parse_optional_positive_dto_u32(
                                req.args.get(1),
                                "invalid_buy_num",
                            )?
                            .unwrap_or(1);
                            buy_tb.push((gid, qty));
                        }
                    }
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_shop
                        .buy_sweep_goods(player, &buy_tb, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                })(),
                "limitShop.getInfo"
                | "discount.getInfo"
                | "mergeDiscount.getInfo"
                | "dailyDiscount.getInfo"
                | "activityBusinessman.getInfo" => Ok(self.activity_shop.get_info(uid, "limit")),
                "weekendShop.getInfo" | "weekGift.getInfo" | "activityWeekGift.getInfo" => {
                    Ok(self.activity_shop.get_info(uid, "weekend"))
                }
                "scoreShop.getInfo" | "activityAnniversary6Shop.getInfo" => {
                    Ok(self.activity_shop.get_info(uid, "score"))
                }
                "limitShop.buy"
                | "discount.buy"
                | "mergeDiscount.buy"
                | "dailyDiscount.buy"
                | "activityBusinessman.buy" => {
                    let pack_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_pack_id")?
                            .unwrap_or(1);
                    match parse_optional_positive_dto_u32(req.args.get(1), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(qty_opt) => {
                            let qty = qty_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.activity_shop
                                .buy_pack(player, "limit", pack_id, qty, 100, 10, 16012, 1, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "weekendShop.buy" | "weekGift.buy" | "activityWeekGift.buy" => {
                    let pack_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_pack_id")?
                            .unwrap_or(1);
                    match parse_optional_positive_dto_u32(req.args.get(1), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(qty_opt) => {
                            let qty = qty_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.activity_shop
                                .buy_pack(player, "weekend", pack_id, qty, 150, 5, 22102, 2, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "scoreShop.buy"
                | "scoreShop.exchange"
                | "activityActiveTaskShop.buy"
                | "activityAnniversary6Shop.buy"
                | "activity8Years.exchangeYearShop"
                | "activity9Years.exchangeShop"
                | "activity9Years.cakeExchange"
                | "happyLottery.happyLotteryShop"
                | "activitySaveGoldExchange.exchangeReward"
                | "activityRareTreasure.exchangeByDailyScore"
                | "activityDoubleGift.exchange" => {
                    let pack_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_pack_id")?
                            .unwrap_or(1);
                    match parse_optional_positive_dto_u32(req.args.get(1), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(qty_opt) => {
                            let qty = qty_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.activity_shop
                                .buy_pack(player, "score", pack_id, qty, 50, 20, 17002, 5, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }

                // --- Tavern Raffle & Recruitment ---
                rpc::RAFFLE_GET_INFO => Ok(self.raffle.get_info(uid, now_ts)),
                rpc::RAFFLE_SINGLE | "raffle.raffle" => {
                    let pool_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_raffle_pool")?
                            .unwrap_or(2);
                    let pool = RafflePool::from_u32(pool_id).ok_or("invalid_raffle_pool")?;
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.raffle.draw_standard(player, pool, 1, true, now_ts);
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 2, 1, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                rpc::RAFFLE_AUTO => {
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.raffle.draw_auto_warrior(player, now_ts);
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 2, 1, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                rpc::RAFFLE_MULTI => {
                    let pool_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_raffle_pool")?
                            .unwrap_or(2);
                    let pool = RafflePool::from_u32(pool_id).ok_or("invalid_raffle_pool")?;
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.raffle.draw_standard(player, pool, 10, false, now_ts);
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 2, 10, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                rpc::RAFFLE_HOT => {
                    let (pos, count) = parse_pos_and_count(req, 1)?;
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .draw_hot_or_red(player, RafflePool::HotLimit, pos, count, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::RAFFLE_MULTI_HOT => {
                    let (pos, _) = parse_pos_and_count(req, 10)?;
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .draw_hot_or_red(player, RafflePool::HotLimit, pos, 10, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::RAFFLE_RED => {
                    let (pos, count) = parse_pos_and_count(req, 1)?;
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .draw_hot_or_red(player, RafflePool::RedHero, pos, count, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::RAFFLE_BUY_TOKEN | "raffle.buyRaffleToken" => (|| -> Result<DtoValue, &'static str> {
                    let a0 =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num")?
                            .unwrap_or(1);
                    let qty_opt = if req.args.len() >= 2 && a0 >= 10_000 {
                        Some(
                            parse_optional_positive_dto_u32(req.args.get(1), "invalid_buy_num")?
                                .unwrap_or(1),
                        )
                    } else {
                        None
                    };
                    let player = self.players.get_mut(&uid).unwrap();
                    let res = if let Some(qty) = qty_opt {
                        self.raffle.buy_token_by_tid(player, a0, qty, now_ts)
                    } else {
                        self.raffle.buy_token(player, a0, now_ts)
                    };
                    res.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                })(),
                rpc::RAFFLE_RECEIVE_LUCK => {
                    let luck_or_idx =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_box_index")?
                            .unwrap_or(500);
                    let choice_idx = parse_optional_nonneg_dto_u32(
                        req.args.get(1),
                        "invalid_hero_choice_index",
                    )?
                    .unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .receive_luck_box(player, RafflePool::Divine, luck_or_idx, choice_idx, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::RAFFLE_RECEIVE_LUCK_HOT => {
                    let luck_or_idx =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_box_index")?
                            .unwrap_or(250);
                    let hot_pos =
                        parse_optional_nonneg_dto_u32(req.args.get(1), "invalid_raffle_pos")?
                            .unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .receive_luck_box(player, RafflePool::HotLimit, luck_or_idx, hot_pos, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::RAFFLE_RECEIVE_LUCK_RED => {
                    let luck_or_idx =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_box_index")?
                            .unwrap_or(250);
                    let red_pos =
                        parse_optional_nonneg_dto_u32(req.args.get(1), "invalid_raffle_pos")?
                            .unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .receive_luck_box(player, RafflePool::RedHero, luck_or_idx, red_pos, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::RAFFLE_REFRESH_HOT => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .refresh_hot_by_hand(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::RECRUITMENT_GET_INFO => Ok(self.raffle.get_recruitment_info(uid)),
                rpc::RECRUITMENT_RECEIVE_REWARD | "recruitment.receiveReward" => {
                    let tier_idx = parse_optional_positive_dto_u32(
                        req.args.first(),
                        "invalid_recruitment_tier",
                    )?
                    .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.raffle
                        .receive_recruitment_reward(player, tier_idx, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }

                // --- PvE Campaign Copy, TimeMachineCopy & Battle Record ---
                rpc::COPY_GET_LIST => {
                    let copy_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_type")?
                            .unwrap_or(1);
                    Ok(self.copy.get_list_ext(uid, copy_type, false))
                }
                "timeMachineCopy.getList" => {
                    let copy_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_type")?
                            .unwrap_or(1);
                    Ok(self.copy.get_list_ext(uid, copy_type, true))
                }
                rpc::COPY_GET_COPY => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    if chapter_id == 0 {
                        Err("invalid_copy_stage")
                    } else {
                        Ok(self.copy.get_chapter_ext(uid, chapter_id, false))
                    }
                }
                "timeMachineCopy.getCopy" => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    if chapter_id == 0 {
                        Err("invalid_copy_stage")
                    } else {
                        Ok(self.copy.get_chapter_ext(uid, chapter_id, true))
                    }
                }
                rpc::USER_BEFORE_LOGIN_BATTLE => {
                    self.copy
                        .attack_stage(&self.players[&uid], 1001, 100101, true)
                }
                rpc::COPY_ATTACK => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    let copy_id = parse_positive_id_arg_or_default(req.args.get(1), 100101);
                    self.copy
                        .attack_stage(&self.players[&uid], chapter_id, copy_id, false)
                }
                "timeMachineCopy.attack" => {
                    let (chapter_id, copy_id) = if req.args.len() >= 2 {
                        (
                            parse_positive_id_arg_or_default(req.args.first(), 1001),
                            parse_positive_id_arg_or_default(req.args.get(1), 100_101),
                        )
                    } else {
                        let cid = parse_positive_id_arg_or_default(req.args.first(), 100_101);
                        let ch = if cid == 0 { 0 } else { (cid / 100).max(1001) };
                        (ch, cid)
                    };
                    self.copy
                        .attack_tm_stage(&self.players[&uid], chapter_id, copy_id)
                }
                rpc::COPY_PASS => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    let copy_id = parse_positive_id_arg_or_default(req.args.get(1), 100101);
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.copy.pass_stage(player, chapter_id, copy_id, now_ts);
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 1, 1, 1);
                        self.achievements.record_achievement(uid, 100_001, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "timeMachineCopy.pass" => {
                    let (chapter_id, copy_id) = if req.args.len() >= 2 {
                        (
                            parse_positive_id_arg_or_default(req.args.first(), 1001),
                            parse_positive_id_arg_or_default(req.args.get(1), 100_101),
                        )
                    } else {
                        let cid = parse_positive_id_arg_or_default(req.args.first(), 100_101);
                        let ch = if cid == 0 { 0 } else { (cid / 100).max(1001) };
                        (ch, cid)
                    };
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.copy.pass_tm_stage(player, chapter_id, copy_id, now_ts);
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 1, 1, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                rpc::COPY_FAIL
                | "copy.fail"
                | "timeMachineCopy.fail"
                | "timeMachineCopy.battleFail" => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    let copy_id = parse_positive_id_arg_or_default(req.args.get(1), 100101);
                    self.copy
                        .battle_fail_ext(uid, chapter_id, copy_id, is_tm)
                }
                rpc::COPY_SWEEP | "timeMachineCopy.sweep" => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    let copy_id = parse_positive_id_arg_or_default(req.args.get(1), 100101);
                    match parse_optional_positive_dto_u32(req.args.get(2), "invalid_sweep_count") {
                        Err(code) => Err(code),
                        Ok(num_opt) => {
                            let num = num_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            let out = self
                                .copy
                                .sweep_stage_ext(player, chapter_id, copy_id, num, now_ts, is_tm);
                            if let Ok((ref ret, _)) = out {
                                let actual = ret
                                    .as_array()
                                    .and_then(|arr| u32::try_from(arr.len()).ok())
                                    .unwrap_or(1)
                                    .max(1);
                                self.daily_task.record_progress(uid, 1, actual, 1);
                            }
                            out.map(|(ret, pushes)| {
                                client_pushes.extend(pushes);
                                ret
                            })
                        }
                    }
                }
                "timeMachineCopy.oneKeySweepCopy" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.copy.one_key_sweep_tm_copy(player, now_ts);
                    if let Ok((ref ret, _)) = out {
                        let actual = ret
                            .get("strongh_num")
                            .and_then(DtoValue::as_u32)
                            .unwrap_or(1)
                            .max(1);
                        self.daily_task.record_progress(uid, 1, actual, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                rpc::COPY_RESET_ATK
                | "copy.resetAtkNum"
                | rpc::COPY_ONE_KEY_RESET_ATK
                | "timeMachineCopy.resetAtk"
                | "timeMachineCopy.resetAtkNum"
                | "timeMachineCopy.oneKeyResetAtk" => {
                    // Real Lua `copy.oneKeyResetAtk` sends `{ copyList }` where `copyList` is an array
                    // of `{ chapterId, copyId }` pairs. Existing tests send scalar `(chapter_id, copy_id)`.
                    let mut batch_pairs: Vec<(u32, u32)> = Vec::new();
                    let is_batch = matches!(
                        req.args.first(),
                        Some(DtoValue::Array(_) | DtoValue::Map(_))
                    );
                    if let Some(first) = req.args.first() {
                        let entries: Vec<&DtoValue> = match first {
                            DtoValue::Array(items) => items.iter().collect(),
                            DtoValue::Map(map) => map.values().collect(),
                            _ => Vec::new(),
                        };
                        for entry in entries {
                            let pair_vals: Vec<&DtoValue> = match entry {
                                DtoValue::Array(items) => items.iter().collect(),
                                DtoValue::Map(map) => map.values().collect(),
                                _ => Vec::new(),
                            };
                            if pair_vals.len() >= 2 {
                                let ch = parse_positive_id_arg_or_default(Some(pair_vals[0]), 0);
                                let cp = parse_positive_id_arg_or_default(Some(pair_vals[1]), 0);
                                if ch > 0 && cp > 0 {
                                    batch_pairs.push((ch, cp));
                                }
                            }
                        }
                    }
                    if is_batch {
                        if batch_pairs.is_empty() {
                            Ok(DtoValue::map([
                                ("ret", DtoValue::from("ok")),
                                ("reset_num", DtoValue::from(0u32)),
                            ]))
                        } else {
                            let player = self.players.get_mut(&uid).unwrap();
                            let mut last_ret = DtoValue::map([
                                ("ret", DtoValue::from("ok")),
                                ("reset_num", DtoValue::from(0u32)),
                            ]);
                            let mut res_err: Option<&'static str> = None;
                            for (chapter_id, copy_id) in batch_pairs {
                                match self.copy.reset_attack_count_ext(
                                    player, chapter_id, copy_id, now_ts, is_tm,
                                ) {
                                    Ok((ret, pushes)) => {
                                        client_pushes.extend(pushes);
                                        last_ret = ret;
                                    }
                                    Err(e) => {
                                        res_err = Some(e);
                                        break;
                                    }
                                }
                            }
                            match res_err {
                                Some(e) => Err(e),
                                None => Ok(last_ret),
                            }
                        }
                    } else {
                        let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                        let copy_id = parse_positive_id_arg_or_default(req.args.get(1), 100101);
                        let player = self.players.get_mut(&uid).unwrap();
                        self.copy
                            .reset_attack_count_ext(player, chapter_id, copy_id, now_ts, is_tm)
                            .map(|(ret, pushes)| {
                                client_pushes.extend(pushes);
                                ret
                            })
                    }
                }
                rpc::COPY_FETCH_PRIZE
                | rpc::COPY_GET_PRIZE
                | "timeMachineCopy.fetchPrize"
                | "timeMachineCopy.getPrize" => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    let box_idx = parse_nonneg_u32_or_default(req.args.get(1), 0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.copy
                        .fetch_chapter_prize_ext(player, chapter_id, box_idx, now_ts, is_tm)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::COPY_FETCH_BOX_REWARD | "timeMachineCopy.fetchBoxReward" => {
                    let chapter_id = parse_positive_id_arg_or_default(req.args.first(), 1001);
                    let copy_id = parse_positive_id_arg_or_default(req.args.get(1), 100101);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.copy
                        .fetch_stage_box_reward_ext(player, chapter_id, copy_id, now_ts, is_tm)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::COPY_FETCH_FRESHER_REWARD | "timeMachineCopy.fetchFresherReward" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.copy
                        .fetch_fresher_reward(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::COPY_GET_FAMOUS_PASS_TIMES => Ok(self.copy.get_famous_pass_times(uid)),
                rpc::COPY_GET_STRONGH_RECORD => Ok(DtoValue::Array(Vec::new())),
                rpc::BATTLE_GET_RECORD => {
                    let brid =
                        parse_optional_nonneg_dto_u64(req.args.first(), "battle_record_not_found")?
                            .unwrap_or(0);
                    self.copy
                        .get_record_blob(brid)
                        .map(DtoValue::Bytes)
                        .ok_or("battle_record_not_found")
                }

                // --- Elite Copy (`ecopy.*` / `copy_elite.*`) ---
                "ecopy.getEliteCopyInfo"
                | "ecopy.getInfo"
                | "copy_elite.getEliteCopyInfo"
                | "copy_elite.getInfo" => Ok(EliteCopyEngine::get_elite_copy_info(&mut self.copy, uid)),
                "ecopy.getCopy" | "copy_elite.getCopy" => {
                    let ch = parse_positive_id_arg_or_default(req.args.first(), 2001);
                    if !(2001..=2170).contains(&ch) {
                        Err("invalid_elite_chapter")
                    } else {
                        Ok(EliteCopyEngine::get_chapter(&mut self.copy, uid, ch))
                    }
                }
                "ecopy.attack" | "copy_elite.attack" => {
                    let ch = parse_positive_id_arg_or_default(req.args.first(), 2001);
                    let stage = parse_positive_id_arg_or_default(req.args.get(1), 200_101);
                    EliteCopyEngine::attack(&mut self.copy, &self.players[&uid], ch, stage)
                }
                "ecopy.pass" | "copy_elite.pass" => {
                    let ch = parse_positive_id_arg_or_default(req.args.first(), 2001);
                    let stage = parse_positive_id_arg_or_default(req.args.get(1), 200_101);
                    let player = self.players.get_mut(&uid).unwrap();
                    EliteCopyEngine::pass(&mut self.copy, player, ch, stage, now_ts).map(
                        |(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        },
                    )
                }
                "ecopy.sweep" | "copy_elite.sweep" => {
                    let ch = parse_positive_id_arg_or_default(req.args.first(), 2001);
                    let stage = parse_positive_id_arg_or_default(req.args.get(1), 200_101);
                    match parse_optional_positive_dto_u32(req.args.get(2), "invalid_sweep_count") {
                        Err(code) => Err(code),
                        Ok(num_opt) => {
                            let num = num_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            EliteCopyEngine::sweep(&mut self.copy, player, ch, stage, num, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "ecopy.reset"
                | "ecopy.resetAtkNum"
                | "copy_elite.reset"
                | "copy_elite.resetAtkNum" => {
                    let ch = parse_positive_id_arg_or_default(req.args.first(), 2001);
                    let stage = parse_positive_id_arg_or_default(req.args.get(1), 200_101);
                    let player = self.players.get_mut(&uid).unwrap();
                    EliteCopyEngine::reset(&mut self.copy, player, ch, stage, now_ts).map(
                        |(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        },
                    )
                }

                // --- Daily Copy (`copy_daily.*` / `acopy.*`) ---
                "copy_daily.getDailyCopyInfo"
                | "copy_daily.getInfo"
                | "copyDaily.getInfo"
                | "acopy.getCopyList"
                | "acopy.getInfo" => {
                    let cid = parse_optional_positive_dto_u32(req.args.first(), "invalid_daily_copy")?;
                    Ok(self.daily_copy.get_info(uid, cid))
                }
                "copy_daily.attack" | "copyDaily.attack" | "acopy.attack" => {
                    let cid = parse_optional_positive_dto_u32(req.args.first(), "invalid_daily_copy")?
                        .unwrap_or(1);
                    let pid = parse_optional_positive_dto_u32(req.args.get(1), "invalid_daily_point")?
                        .unwrap_or(101);
                    self.daily_copy
                        .attack(&self.players[&uid], cid, pid, &mut self.copy)
                }
                "copy_daily.pass" | "copyDaily.pass" | "acopy.pass" => {
                    let cid = parse_optional_positive_dto_u32(req.args.first(), "invalid_daily_copy")?
                        .unwrap_or(1);
                    let pid = parse_optional_positive_dto_u32(req.args.get(1), "invalid_daily_point")?
                        .unwrap_or(101);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.daily_copy
                        .pass(player, cid, pid, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "copy_daily.sweep" | "copyDaily.sweep" | "acopy.sweep" => {
                    let cid = parse_optional_positive_dto_u32(req.args.first(), "invalid_daily_copy")?
                        .unwrap_or(1);
                    let pid = parse_optional_positive_dto_u32(req.args.get(1), "invalid_daily_point")?
                        .unwrap_or(101);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.daily_copy
                        .sweep(player, cid, pid, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "copy_daily.buyAtkNum"
                | "copy_daily.addNum"
                | "copyDaily.buyAtkNum"
                | "acopy.buyAtkNum" => {
                    let cid = parse_optional_positive_dto_u32(req.args.first(), "invalid_daily_copy")?
                        .unwrap_or(1);
                    match parse_optional_positive_dto_u32(req.args.get(1), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.daily_copy
                                .buy_atk_num(player, cid, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }

                // --- Babel Tower (`babeltower.*` — all 12 RPCs) ---
                "babeltower.getBabeltowerInfo" | "babeltower.getInfo" => {
                    Ok(self.babel_tower.get_babeltower_info(uid, now_ts))
                }
                "babeltower.getBagInfo" => Ok(self.babel_tower.get_bag_info(uid)),
                "babeltower.setIdx" => {
                    let floor = parse_optional_positive_dto_u32(req.args.first(), "invalid_floor")?
                        .unwrap_or(1);
                    let idx = parse_optional_nonneg_dto_u32(req.args.get(1), "invalid_idx")?
                        .unwrap_or(1);
                    self.babel_tower.set_idx(uid, floor, idx)
                }
                "babeltower.attack" | "babeltower.enterLevel" => {
                    let floor = parse_optional_positive_dto_u32(req.args.first(), "invalid_floor")?
                        .unwrap_or(1);
                    let idx = parse_optional_nonneg_dto_u32(req.args.get(1), "invalid_idx")?
                        .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_tower
                        .attack(player, floor, idx, &mut self.copy, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "babeltower.passFloor" | "babeltower.pass" => {
                    let floor = parse_optional_nonneg_dto_u32(req.args.first(), "invalid_floor")?
                        .unwrap_or(0);
                    self.babel_tower.pass_floor(uid, floor)
                }
                "babeltower.answer" => {
                    let floor = parse_optional_nonneg_dto_u32(req.args.first(), "invalid_floor")?
                        .unwrap_or(0);
                    let idx = parse_optional_nonneg_dto_u32(req.args.get(1), "invalid_idx")?
                        .unwrap_or(2);
                    let choice = parse_optional_nonneg_dto_u32(req.args.get(2), "invalid_choice")?
                        .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_tower
                        .answer(player, floor, idx, choice, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "babeltower.specialEvent" => {
                    let floor = parse_optional_nonneg_dto_u32(req.args.first(), "invalid_floor")?
                        .unwrap_or(0);
                    let idx = parse_optional_nonneg_dto_u32(req.args.get(1), "invalid_idx")?
                        .unwrap_or(4);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_tower
                        .special_event(player, floor, idx, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "babeltower.sweep" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_tower
                        .sweep(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "babeltower.reset" => Ok(self.babel_tower.reset(uid, now_ts)),
                "babeltower.buyAtkNum" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.babel_tower
                                .buy_atk_num(player, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "babeltower.receiveReward" => {
                    let reward_type = parse_optional_positive_dto_u32(
                        req.args.first(),
                        "invalid_reward_type",
                    )?
                    .unwrap_or(1);
                    let target_id =
                        parse_optional_positive_dto_u32(req.args.get(1), "invalid_reward_target")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_tower
                        .receive_reward(player, reward_type, target_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "babeltower.autoReceiveReward" => {
                    let reward_type = parse_optional_positive_dto_u32(
                        req.args.first(),
                        "invalid_reward_type",
                    )?
                    .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.babel_tower
                        .auto_receive_reward(player, reward_type, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }

                // --- Trial Tower & Purgatory (`dota.*`, `tmDota.*`, `timeMachineDotaTop.*`, `purgatory.*`) ---
                "dota.getInfo"
                | "dota.getDotaInfo"
                | "purgatory.getInfo"
                | "purgatory.getPurgatoryInfo" => Ok(self.dota_tower.get_info(uid)),
                "dota.attack"
                | "dota.attackNormalTower"
                | "dota.attackElite"
                | "dota.attackEliteTower"
                | "purgatory.attack"
                | "purgatory.attackPurgatory" => {
                    let layer = parse_optional_positive_dto_u32(req.args.first(), "invalid_layer")?
                        .unwrap_or(1);
                    self.dota_tower
                        .attack_ext(&self.players[&uid], layer, is_tm, &mut self.copy)
                }
                "dota.pass" | "dota.battleResult" | "dota.resultNormalTower" => {
                    let layer = parse_optional_positive_dto_u32(req.args.first(), "invalid_layer")?
                        .unwrap_or(1);
                    let is_win = req
                        .args
                        .get(2)
                        .and_then(DtoValue::as_bool)
                        .or_else(|| req.args.get(1).and_then(DtoValue::as_bool))
                        .unwrap_or(true);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .pass(player, 0, layer, is_win, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dota.passElite" | "dota.passEliteTower" => {
                    let layer = parse_optional_positive_dto_u32(req.args.first(), "invalid_layer")?
                        .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .pass(player, 1, layer, true, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "purgatory.pass" | "purgatory.passPurgatory" => {
                    let layer = parse_optional_positive_dto_u32(req.args.first(), "invalid_layer")?
                        .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .pass(player, 2, layer, true, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dota.openBox" | "dota.openBoxReward" | "purgatory.openBox" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .open_box_ext(player, is_tm, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dota.sweep" | "dota.sweepNormalTower" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower.sweep(player, 0, now_ts).map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "dota.sweepNormalTowerQuick" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .quick_sweep(player, is_tm, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dota.oneKeySweepNormalTower" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .one_key_sweep_normal_tower(player, is_tm, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dota.sweepElite" | "dota.sweepEliteTower" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower.sweep(player, 1, now_ts).map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "purgatory.sweep" | "purgatory.sweepPurgatory" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower.sweep(player, 2, now_ts).map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "dota.reset" | "dota.resetNormalTower" | "purgatory.reset" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower.reset(player, now_ts).map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "dota.buyAtkNum" | "dota.buyNormalAttackNum" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.dota_tower
                                .buy_atk_num(player, 0, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "dota.buyEliteAtkNum" | "dota.buyEliteAttackNum" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.dota_tower
                                .buy_atk_num(player, 1, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "purgatory.buyAtkNum" | "purgatory.buyTime" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.dota_tower
                                .buy_atk_num(player, 2, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "timeMachineDotaTop.getInfo" => Ok(self.dota_tower.top_get_info(uid)),
                "timeMachineDotaTop.getLayerRank" => Ok(self
                    .dota_tower
                    .top_get_layer_rank(&self.players[&uid], &self.players)),
                "timeMachineDotaTop.getRankHistory" => {
                    Ok(self.dota_tower.top_get_rank_history(uid, now_ts))
                }
                "timeMachineDotaTop.recTodayReward" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .top_rec_today_reward(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineDotaTop.recRankReward" => {
                    let activity_day =
                        parse_optional_nonneg_dto_u64(req.args.first(), "invalid_activity_day")?
                            .unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.dota_tower
                        .top_rec_rank_reward(player, activity_day, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineDotaTop.getFormation" => {
                    let target_pid = dto_to_key_string(req.args.get(1).or_else(|| req.args.first()));
                    Ok(self.arena.build_other_formation_dto(
                        &target_pid,
                        &self.players[&uid],
                        &self.players,
                    ))
                }

                // --- Awake Copy (`awakeCopy.*`) ---
                "awakeCopy.getAwakeCopyInfo" | "awakeCopy.getInfo" => {
                    Ok(self.awake_copy.get_info(uid))
                }
                "awakeCopy.getRoomList" | "team.getRoomList" => {
                    Ok(AwakeCopyEngine::get_room_list())
                }
                "awakeCopy.quickBattle" | "awakeCopy.attack" => {
                    let copy_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_stage")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.awake_copy
                        .quick_battle(player, copy_id, &mut self.copy, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "awakeCopy.buyNum" | "awakeCopy.buyAtkNum" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.awake_copy
                                .buy_num(player, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }

                // --- Rebel Army, World Boss & Fiend (`rebel.*`, `boss.*`, `fiend.*`) ---
                "rebel.getRebelInfo" | "rebel.getInfo" => {
                    Ok(self.world_boss_rebel.get_rebel_info(&self.players[&uid], now_ts))
                }
                "rebel.enterRebel" | "rebel.enter" => {
                    Ok(self.world_boss_rebel.enter_rebel(&self.players[&uid]))
                }
                "rebel.attackRebel" | "rebel.attack" => {
                    let rebel_id =
                        parse_optional_positive_dto_u64(req.args.first(), "invalid_rebel_id")?
                            .unwrap_or(1);
                    let mode =
                        parse_optional_positive_dto_u32(req.args.get(1), "invalid_attack_mode")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.world_boss_rebel
                        .attack_rebel(player, rebel_id, mode, &mut self.copy, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "rebel.buyRebelAtkNum" | "rebel.buyAtkNum" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.world_boss_rebel
                                .buy_rebel_atk_num(player, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                "boss.getBossData" | "boss.getInfo" => {
                    Ok(self.world_boss_rebel.get_boss_data(&self.players[&uid], now_ts))
                }
                "boss.attack" | "boss.attackBoss" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.world_boss_rebel
                        .attack_boss(player, &mut self.copy, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "boss.getFiendInfo" => Ok(self
                    .world_boss_rebel
                    .get_boss_fiend_info(&self.players[&uid], now_ts)),
                "fiend.getFiendInfo" | "fiend.enter" => {
                    Ok(self.world_boss_rebel.get_fiend_info(now_ts))
                }

                // --- Territory Exploration (`discover.*`) ---
                "discover.getRewardCity" | "discover.getInfo" => {
                    Ok(self.discover.get_reward_city(uid))
                }
                "discover.getDiscover" => {
                    let city_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_city_id")?
                            .unwrap_or(1);
                    Ok(self.discover.get_discover(uid, city_id))
                }
                "discover.attack" => {
                    let city_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_city_id")?
                            .unwrap_or(1);
                    self.discover
                        .attack(&self.players[&uid], city_id, &mut self.copy)
                }
                "discover.pass" => {
                    let city_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_city_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.discover
                        .pass(player, city_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "discover.patrol" => {
                    let city_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_city_id")?
                            .unwrap_or(1);
                    self.discover.patrol(uid, city_id, now_ts)
                }
                "discover.receivePatrolReward" => {
                    let city_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_city_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.discover
                        .receive_patrol_reward(player, city_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }

                // --- Devil Copy & Soaring Copy (`devilCopy.*` & `soaringCopy.*`) ---
                "devilCopy.getLoginInfo" => Ok(self.devil_copy.get_login_info(uid)),
                "devilCopy.getInfo" => Ok(self.devil_copy.get_info(uid)),
                "devilCopy.getCopy" => {
                    let sid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_stage")?
                            .unwrap_or(1);
                    Ok(self.devil_copy.get_copy(sid))
                }
                "devilCopy.attack" => {
                    let sid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_stage")?
                            .unwrap_or(1);
                    self.devil_copy
                        .attack(&self.players[&uid], sid, &mut self.copy)
                }
                "devilCopy.pass" => {
                    let sid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_stage")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.devil_copy
                        .pass(player, sid, &mut self.copy, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "devilCopy.buyAttackTimes" | "devilCopy.buyAtkNum" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.devil_copy
                                .buy_attack_times(player, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }

                "soaringCopy.getLoginInfo" => Ok(self.soaring_copy.get_login_info(uid)),
                "soaringCopy.getInfo" => Ok(self.soaring_copy.get_info(uid)),
                "soaringCopy.getCopy" => {
                    let sid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_stage")?
                            .unwrap_or(1);
                    Ok(self.soaring_copy.get_copy(sid))
                }
                "soaringCopy.attack" => {
                    let sid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_stage")?
                            .unwrap_or(1);
                    self.soaring_copy
                        .attack(&self.players[&uid], sid, &mut self.copy)
                }
                "soaringCopy.pass" => {
                    let sid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_copy_stage")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.soaring_copy
                        .pass(player, sid, &mut self.copy, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "soaringCopy.buyAttackTimes" | "soaringCopy.buyAtkNum" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.soaring_copy
                                .buy_attack_times(player, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }

                // --- Arena (`arena.*`, `timeMachineArena.*`, `tmArena.*`) ---
                rpc::ARENA_ENTER | rpc::ARENA_GET_BASE_DATA | rpc::ARENA_GET_ARENA_INFO => {
                    Ok(self.arena.enter_arena_at(&self.players[&uid], now_ts))
                }
                rpc::ARENA_GET_RANK_LIST => Ok(self.arena.get_rank_list()),
                rpc::ARENA_LEAVE | "tmArena.leaveArena" | "timeMachineArena.leaveArena" => {
                    Ok(DtoValue::map([("ret", DtoValue::from("ok"))]))
                }
                rpc::ARENA_CHALLENGE => {
                    let target_pos = parse_positive_id_arg_or_default(
                        req.args.get(1).or_else(|| req.args.first()),
                        1,
                    );
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self
                        .arena
                        .challenge(player, target_pos, &mut self.copy, now_ts);
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 3, 1, 1);
                    }
                    out.map(|(ret, sp, pp)| {
                        client_pushes.extend(sp);
                        peer_pushes.extend(pp);
                        ret
                    })
                }
                rpc::ARENA_QUICK_CHALLENGE | "tmArena.quickChallenge" => {
                    let my_pos = self.arena.ensure_registered(&self.players[&uid]);
                    let a0 = parse_positive_id_arg_or_default(req.args.first(), 1);
                    // `ArenaProxy.lua:198` passes `[my_pos, target_pos, target_uid, bPassFight]`
                    // (a single quick challenge, NEVER a multi-sweep using `target_uid` as count!).
                    let target_res: Result<(u32, u32), &'static str> =
                        if req.args.len() >= 3 || (a0 == my_pos && req.args.len() == 2) {
                            let tp = parse_positive_id_arg_or_default(req.args.get(1), 1);
                            Ok((tp, 1u32))
                        } else if req.args.len() == 2 {
                            parse_optional_positive_dto_u32(
                                req.args.get(1),
                                "invalid_sweep_count",
                            )
                            .map(|cnt_opt| (a0, cnt_opt.unwrap_or(1)))
                        } else {
                            Ok((a0, 1u32))
                        };
                    match target_res {
                        Err(code) => Err(code),
                        Ok((target_pos, count)) => {
                            let player = self.players.get_mut(&uid).unwrap();
                            let out = self.arena.sweep(player, target_pos, count, now_ts);
                            if let Ok((ref ret, _)) = out {
                                let actual = ret
                                    .get("rounds")
                                    .and_then(DtoValue::as_array)
                                    .and_then(|arr| u32::try_from(arr.len()).ok())
                                    .unwrap_or(1)
                                    .max(1);
                                self.daily_task.record_progress(uid, 3, actual, 1);
                            }
                            out.map(|(ret, pushes)| {
                                client_pushes.extend(pushes);
                                ret
                            })
                        }
                    }
                }
                rpc::ARENA_SWEEP | "tmArena.sweep" => {
                    let my_pos = self.arena.ensure_registered(&self.players[&uid]);
                    let a0 = parse_positive_id_arg_or_default(req.args.first(), 1);
                    let target_res: Result<(u32, u32), &'static str> =
                        if a0 == my_pos && req.args.len() >= 2 {
                            let tp = parse_positive_id_arg_or_default(req.args.get(1), 1);
                            parse_optional_positive_dto_u32(
                                req.args.get(2),
                                "invalid_sweep_count",
                            )
                            .map(|cnt_opt| (tp, cnt_opt.unwrap_or(5)))
                        } else {
                            parse_optional_positive_dto_u32(
                                req.args.get(1),
                                "invalid_sweep_count",
                            )
                            .map(|cnt_opt| (a0, cnt_opt.unwrap_or(5)))
                        };
                    match target_res {
                        Err(code) => Err(code),
                        Ok((target_pos, count)) => {
                            let player = self.players.get_mut(&uid).unwrap();
                            let out = self.arena.sweep(player, target_pos, count, now_ts);
                            if let Ok((ref ret, _)) = out {
                                let actual = ret
                                    .get("rounds")
                                    .and_then(DtoValue::as_array)
                                    .and_then(|arr| u32::try_from(arr.len()).ok())
                                    .unwrap_or(1)
                                    .max(1);
                                self.daily_task.record_progress(uid, 3, actual, 1);
                            }
                            out.map(|(ret, pushes)| {
                                client_pushes.extend(pushes);
                                ret
                            })
                        }
                    }
                }
                rpc::ARENA_BUY_TIMES
                | "arena.buyAtkNum"
                | "arena.buyAddedChallenge"
                | "tmArena.buyChallengeTimes"
                | "tmArena.buyAtkNum"
                | "tmArena.buyAddedChallenge" => {
                    match parse_optional_positive_dto_u32(req.args.first(), "invalid_buy_num") {
                        Err(code) => Err(code),
                        Ok(count_opt) => {
                            let count = count_opt.unwrap_or(1);
                            let player = self.players.get_mut(&uid).unwrap();
                            self.arena
                                .buy_atk_num(player, count, now_ts)
                                .map(|(ret, pushes)| {
                                    client_pushes.extend(pushes);
                                    ret
                                })
                        }
                    }
                }
                rpc::ARENA_FETCH_REWARD
                | "arena.receiveRankReward"
                | "arena.sendRankReward"
                | "tmArena.fetchReward"
                | "tmArena.receiveRankReward"
                | "tmArena.sendRankReward" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.arena
                        .receive_rank_reward(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "arena.refreshPlayerList" | "tmArena.refreshPlayerList" => {
                    Ok(self.arena.refresh_player_list(&self.players[&uid]))
                }
                "arena.clearFightCd" | "tmArena.clearFightCd" => Ok(DtoValue::map([
                    ("ret", DtoValue::from("ok")),
                    ("my_fightCD", DtoValue::from(0u32)),
                ])),
                rpc::ARENA_FETCH_NUM_REWARD | "tmArena.fetchChallengeNumReward" => {
                    let reward_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_reward_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.arena
                        .fetch_challenge_num_reward(player, reward_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineArena.getInfo"
                | "timeMachineArena.getArenaInfo"
                | "timeMachineArena.getBaseData"
                | "timeMachineArena.enterArena"
                | "tmArena.getInfo"
                | "tmArena.getArenaInfo"
                | "tmArena.getBaseData"
                | "tmArena.enterArena" => Ok(self
                    .arena
                    .tm_get_info_with_time(&self.players[&uid], now_ts)),
                "timeMachineArena.enter" | "tmArena.enter" => {
                    let _ = self.arena.ensure_registered(&self.players[&uid]);
                    Ok(DtoValue::from("ok"))
                }
                "timeMachineArena.leave" | "tmArena.leave" => Ok(DtoValue::from("ok")),
                "timeMachineArena.match" | "tmArena.match" => {
                    Ok(self.arena.tm_match(&self.players[&uid], false, now_ts))
                }
                "timeMachineArena.refreshMatchPlayer" | "tmArena.refreshMatchPlayer" => {
                    Ok(self.arena.tm_match(&self.players[&uid], true, now_ts))
                }
                "timeMachineArena.attackMatchPlayer" | "tmArena.attackMatchPlayer" => {
                    let target_pid = dto_to_key_string(req.args.get(1).or_else(|| req.args.first()));
                    let snapshot = self.players.clone();
                    let player = self.players.get_mut(&uid).unwrap();
                    self.arena
                        .tm_attack_match_player(player, &target_pid, &snapshot, &mut self.copy, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineArena.challengeWinner" | "tmArena.challengeWinner" => {
                    let target_pid = dto_to_key_string(req.args.get(1).or_else(|| req.args.first()));
                    let snapshot = self.players.clone();
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.arena.tm_challenge_winner(
                        player,
                        &target_pid,
                        &snapshot,
                        &mut self.copy,
                        now_ts,
                    );
                    if let Ok((ref ret, _)) = out {
                        if ret.get("err").and_then(DtoValue::as_str) == Some("ok") {
                            self.daily_task.record_progress(uid, 3, 1, 1);
                        }
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "timeMachineArena.getDefendRank" | "tmArena.getDefendRank" => Ok(self
                    .arena
                    .tm_get_defend_rank(&self.players[&uid], &self.players)),
                "timeMachineArena.getFormation" | "tmArena.getFormation" => {
                    let target_pid = dto_to_key_string(req.args.get(1).or_else(|| req.args.first()));
                    Ok(self.arena.build_other_formation_dto(
                        &target_pid,
                        &self.players[&uid],
                        &self.players,
                    ))
                }
                "timeMachineArena.getRankHistory" | "tmArena.getRankHistory" => {
                    Ok(self.arena.tm_get_rank_history(uid, now_ts))
                }
                "timeMachineArena.recRankReward" | "tmArena.recRankReward" => {
                    let activity_day =
                        parse_optional_nonneg_dto_u64(req.args.first(), "invalid_activity_day")?
                            .unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.arena
                        .tm_rec_rank_reward(player, activity_day, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineArena.challenge" | "tmArena.challenge" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    let out = self.arena.tm_challenge(player, &mut self.copy, now_ts);
                    if out.is_ok() {
                        self.daily_task.record_progress(uid, 3, 1, 1);
                    }
                    out.map(|(ret, pushes)| {
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "timeMachineArena.recTodayReward" | "tmArena.recTodayReward" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.arena
                        .tm_rec_today_reward(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineArena.recChallengeReward" | "tmArena.recChallengeReward" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.arena
                        .tm_rec_challenge_reward(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }

                // --- Time Machine Progress, TreasureBox, HeroBook, CrossGuildWar, WorldChampion ---
                "progress.getInfo" => {
                    let max_copy = self.copy.max_tm_copy_stage_id(uid);
                    let max_dota = self.dota_tower.max_normal_layer(uid);
                    Ok(self
                        .tm_progress
                        .get_info(&self.players[&uid], max_copy, max_dota))
                }
                "progress.receiveReward" => {
                    let id = parse_optional_positive_dto_u32(req.args.first(), "invalid_reward_id")?
                        .unwrap_or(0);
                    let max_copy = self.copy.max_tm_copy_stage_id(uid);
                    let max_dota = self.dota_tower.max_normal_layer(uid);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.tm_progress
                        .receive_reward(player, max_copy, max_dota, id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineTreasureBox.getInfo" => Ok(self.tm_treasure_box.get_info(uid)),
                "timeMachineTreasureBox.openBox" => {
                    let box_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_box_id")?
                            .unwrap_or(1);
                    let explicit_count =
                        parse_optional_positive_dto_u32(req.args.get(1), "invalid_open_count")?;
                    let player = self.players.get_mut(&uid).unwrap();
                    self.tm_treasure_box
                        .open_box(player, box_id, explicit_count, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "timeMachineTreasureBox.boxLevelUp" => {
                    let box_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_box_id")?
                            .unwrap_or(1);
                    self.tm_treasure_box.box_level_up(uid, box_id)
                }
                "heroBook.getInfo" => Ok(self.hero_book.get_info(&self.players[&uid])),
                "heroBook.activate" => {
                    let htid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_hero_id")?
                            .unwrap_or(0);
                    self.hero_book.activate(uid, htid)
                }
                "crossGuildWar.getTaskInfo" => Ok(self.super_map_tasks.get_task_info(uid)),
                "crossGuildWar.getHostInfo" => Ok(TownRoomManager::imperial_city_host_dto(
                    "127.0.0.1",
                    self.bound_tcp_port,
                    &req.token,
                )),
                "crossGuildWar.login" => Ok(DtoValue::map([
                    ("ret", DtoValue::from("ok")),
                    ("uid", DtoValue::from(uid)),
                    ("server_id", DtoValue::from(self.players[&uid].server_id.as_str())),
                ])),
                "crossGuildWar.userEnter" => {
                    let (ret, pushes) =
                        self.super_map
                            .user_enter(&self.players[&uid], &self.players, now_ts);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuildWar.userLeave" => Ok(self.super_map.user_leave(uid)),
                "crossGuildWar.justPlay" => {
                    let (ret, pushes) = self.super_map.just_play(uid, now_ts);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuildWar.preMarch" => {
                    let target =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_target")?
                            .unwrap_or(100_301);
                    Ok(self.super_map.pre_march(uid, target))
                }
                "crossGuildWar.march" => {
                    let target =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_target")?
                            .unwrap_or(100_301);
                    let (ret, pushes) = self.super_map.march(uid, target, now_ts);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuildWar.marchSpeedUp" => {
                    let (ret, pushes) = self.super_map.march_speed_up(uid, now_ts);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuildWar.reborn" => {
                    let (ret, pushes) = self.super_map.reborn(uid, now_ts);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuildWar.revive" => {
                    let (ret, pushes) = self.super_map.revive(uid, now_ts);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuildWar.challenge" => {
                    let target_uid =
                        parse_optional_nonneg_dto_u64(req.args.first(), "invalid_target_uid")?
                            .unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    let (ret, pushes) =
                        self.super_map
                            .challenge(player, target_uid, &mut self.copy, now_ts);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuildWar.register" => Ok(self.super_map.register(&self.players[&uid])),
                "crossGuildWar.getProceedInfo" => {
                    Ok(self.super_map.get_proceed_info(uid, now_ts))
                }
                "crossGuildWar.receivePorceed" | "crossGuildWar.receiveProceed" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.super_map
                        .receive_proceed(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "crossGuildWar.getGuildRankList" => Ok(self
                    .super_map
                    .get_guild_rank_list(&self.players[&uid], &self.players)),
                "crossGuildWar.getPersonalRankList" => Ok(self
                    .super_map
                    .get_personal_rank_list(&self.players[&uid], &self.players)),
                "crossGuildWar.getPromoted" => Ok(self
                    .super_map
                    .get_promoted(&self.players[&uid], &self.players)),
                "crossGuildWar.getJointMemberList" => {
                    let gid = parse_optional_nonneg_dto_u64(
                        req.args.get(1).or_else(|| req.args.first()),
                        "invalid_guild_id",
                    )?
                    .unwrap_or(0);
                    Ok(self.super_map.get_joint_member_list(
                        gid,
                        &self.players[&uid],
                        &self.players,
                    ))
                }
                "crossGuildWar.getGuildBattleLog" | "crossGuildWar.GetGuildBattleLog" => Ok(self
                    .super_map
                    .get_guild_battle_log(&self.players[&uid], &self.players)),
                "crossGuildWar.receiveGuildGift" => {
                    let prod_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_product_id")?
                            .unwrap_or(1);
                    let gift_idx =
                        parse_optional_nonneg_dto_u32(req.args.get(1), "invalid_gift_idx")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.super_map
                        .receive_guild_gift(player, prod_id, gift_idx, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "worldChampion.getInfo" => Ok(DtoValue::map([("ret", DtoValue::from("data_empty"))])),

                // --- Cross-Server Guild (`[tm]CrossGuild.*`, `[tm]CrossGuildNameActivity.*`, `[tm]CrossGuildTech.*`, `[tm]CGCBBoss.*`) ---
                "crossGuild.getGuildList" => {
                    let offset = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0) as usize;
                    let limit = req.args.get(1).and_then(DtoValue::as_u64).unwrap_or(10) as usize;
                    Ok(self
                        .cross_guild
                        .get_guild_list(uid, offset, limit, None, &self.players))
                }
                "crossGuild.getGuildListByName" => {
                    let offset = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0) as usize;
                    let limit = req.args.get(1).and_then(DtoValue::as_u64).unwrap_or(10) as usize;
                    let query = dto_to_key_string(req.args.get(2));
                    Ok(self.cross_guild.get_guild_list(
                        uid,
                        offset,
                        limit,
                        Some(&query),
                        &self.players,
                    ))
                }
                "crossGuild.applyGuild" => {
                    let gid =
                        parse_optional_nonneg_dto_u64(req.args.first(), "invalid_guild_id")?
                            .unwrap_or(0);
                    Ok(self
                        .cross_guild
                        .apply_guild(&self.players[&uid], gid, now_ts))
                }
                "crossGuild.cancelApply" => {
                    let gid =
                        parse_optional_nonneg_dto_u64(req.args.first(), "invalid_guild_id")?
                            .unwrap_or(0);
                    Ok(self.cross_guild.cancel_apply(uid, gid))
                }
                "crossGuild.createGuild" => {
                    let name = dto_to_key_string(req.args.first());
                    let res = {
                        let player = self.players.get_mut(&uid).unwrap();
                        self.cross_guild.create_guild(player, &name, now_ts)
                    };
                    res.map(|(ret, pushes)| {
                        self.cross_guild.sync_players(&mut self.players);
                        client_pushes.extend(pushes);
                        ret
                    })
                }
                "crossGuild.getGuildInfo" => Ok(self
                    .cross_guild
                    .get_guild_info(uid, &self.players, now_ts)),
                "crossGuild.getMemberInfo" => {
                    let target_sid = req.args.first().and_then(DtoValue::as_u32);
                    let target_pid = dto_to_key_string(req.args.get(1));
                    let pid_opt = if target_pid.is_empty() {
                        None
                    } else {
                        Some(target_pid.as_str())
                    };
                    Ok(self.cross_guild.get_member_info(
                        uid,
                        target_sid,
                        pid_opt,
                        &self.players,
                        now_ts,
                    ))
                }
                "crossGuild.getGuildApplyList" => {
                    let offset = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0) as usize;
                    let limit = req.args.get(1).and_then(DtoValue::as_u64).unwrap_or(10) as usize;
                    Ok(self.cross_guild.get_guild_apply_list(uid, offset, limit))
                }
                "crossGuild.getMemberList" => {
                    let offset = req.args.first().and_then(DtoValue::as_u64).unwrap_or(0) as usize;
                    let limit = req.args.get(1).and_then(DtoValue::as_u64).unwrap_or(25) as usize;
                    Ok(self.cross_guild.get_member_list(
                        uid,
                        offset,
                        limit,
                        &self.players,
                        now_ts,
                    ))
                }
                "crossGuild.getDynamicList" => Ok(self.cross_guild.get_dynamic_list(uid)),
                "crossGuild.sign" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.cross_guild
                        .sign(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "crossGuild.quitGuild" => {
                    let mut caller = self.players.get(&uid).cloned().unwrap();
                    let ret = self
                        .cross_guild
                        .quit_guild(&mut caller, &mut self.players, now_ts);
                    if let Some(slot) = self.players.get_mut(&uid) {
                        *slot = caller;
                    }
                    self.cross_guild.sync_players(&mut self.players);
                    Ok(ret)
                }
                "crossGuild.dismiss" => {
                    let ret = self.cross_guild.dismiss(uid, &mut self.players, now_ts);
                    self.cross_guild.sync_players(&mut self.players);
                    Ok(ret)
                }
                "crossGuild.agreeApply" => {
                    let qid = dto_to_key_string(req.args.first())
                        .parse::<u64>()
                        .unwrap_or(0);
                    let (ret, pushes) =
                        self.cross_guild
                            .agree_apply(uid, qid, &mut self.players, now_ts);
                    self.cross_guild.sync_players(&mut self.players);
                    peer_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuild.refuseApply" => {
                    let qid = dto_to_key_string(req.args.first())
                        .parse::<u64>()
                        .unwrap_or(0);
                    Ok(self.cross_guild.refuse_apply(uid, qid))
                }
                "crossGuild.refuseAllApply" => Ok(self.cross_guild.refuse_all_apply(uid)),
                "crossGuild.kickMember" => {
                    let target_sid =
                        parse_optional_nonneg_dto_u32(req.args.first(), "invalid_server_id")?
                            .unwrap_or(0);
                    let target_pid = dto_to_key_string(req.args.get(1));
                    let (ret, pushes) = self.cross_guild.kick_member(
                        uid,
                        target_sid,
                        &target_pid,
                        &mut self.players,
                        now_ts,
                    );
                    self.cross_guild.sync_players(&mut self.players);
                    peer_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuild.setMemberType" => {
                    let target_sid =
                        parse_optional_nonneg_dto_u32(req.args.first(), "invalid_server_id")?
                            .unwrap_or(0);
                    let target_pid = dto_to_key_string(req.args.get(1));
                    let new_type =
                        parse_optional_positive_dto_u32(req.args.get(2), "invalid_member_type")?
                            .unwrap_or(3);
                    Ok(self.cross_guild.set_member_type(
                        uid,
                        target_sid,
                        &target_pid,
                        new_type,
                        now_ts,
                    ))
                }
                "crossGuild.transPresident" => {
                    let target_sid =
                        parse_optional_nonneg_dto_u32(req.args.first(), "invalid_server_id")?
                            .unwrap_or(0);
                    let target_pid = dto_to_key_string(req.args.get(1));
                    Ok(self.cross_guild.trans_president(
                        uid,
                        target_sid,
                        &target_pid,
                        now_ts,
                    ))
                }
                "crossGuild.impeach" => Ok(self.cross_guild.impeach(uid, now_ts)),
                "crossGuild.modifyPost" => {
                    let post = dto_to_key_string(req.args.first());
                    Ok(self.cross_guild.modify_post(uid, &post))
                }
                "crossGuild.modifySlogan" => {
                    let slogan = dto_to_key_string(req.args.first());
                    Ok(self.cross_guild.modify_slogan(uid, &slogan))
                }
                "crossGuild.modifyName" => {
                    let new_name = dto_to_key_string(req.args.first());
                    let password = dto_to_key_string(req.args.get(1));
                    let (ret, pushes) = {
                        let player = self.players.get_mut(&uid).unwrap();
                        self.cross_guild
                            .modify_name(player, &new_name, &password, now_ts)
                    };
                    self.cross_guild.sync_players(&mut self.players);
                    client_pushes.extend(pushes);
                    Ok(ret)
                }
                "crossGuild.modifyPassWd" => {
                    let old_pw = dto_to_key_string(req.args.first());
                    let new_pw = dto_to_key_string(req.args.get(1));
                    Ok(self.cross_guild.modify_pass_wd(uid, &old_pw, &new_pw))
                }
                "crossGuild.modifyQQ" => {
                    let qq = dto_to_key_string(req.args.first());
                    Ok(self.cross_guild.modify_qq(uid, &qq))
                }
                "crossGuild.modifyIcon" => {
                    let icon_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_icon_id")?
                            .unwrap_or(1);
                    let ret = self.cross_guild.modify_icon(uid, icon_id);
                    self.cross_guild.sync_players(&mut self.players);
                    Ok(ret)
                }
                "crossGuild.contribute" => {
                    let build_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_build_type")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.cross_guild
                        .contribute(player, build_type, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "crossGuild.getReward" => {
                    let box_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_box_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.cross_guild
                        .get_reward(player, box_type, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "crossGuildNameActivity.getInfo" => {
                    Ok(self.cross_guild.get_name_activity_info(uid, now_ts))
                }
                "crossGuildNameActivity.recReward" => Ok(DtoValue::from("close")),
                "crossGuildTech.getInfo" => Ok(self.cross_guild.get_tech_info(uid)),
                "crossGuildTech.levelUp" => {
                    let tech_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_tech_id")?
                            .unwrap_or(1);
                    Ok(self.cross_guild.tech_level_up(uid, tech_id))
                }
                "cGCBBoss.getBaseInfo" | "CGCBBoss.getBaseInfo" => Ok(DtoValue::from("close")),

                // --- Sign, SuperCheckin, Online, DailyTask, MainTask, Achievements & EatChicken ---
                rpc::SIGN_GET_INFO | "sign.getSignInfo" | "sign.getNormalInfo" => {
                    let rech_nb = self
                        .players
                        .get(&uid)
                        .map_or(0, |p| p.gold_recharge_accum_all);
                    Ok(self
                        .sign_online
                        .get_sign_info_with_recharge(uid, rech_nb, now_ts))
                }
                rpc::SIGN_TODAY | rpc::SIGN_GAIN_NORMAL => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.sign_online
                        .sign_today(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SIGN_GAIN_ACC => {
                    let req_days =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_sign_days")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.sign_online
                        .gain_acc_sign_reward(player, req_days, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SIGN_GAIN_VIP => {
                    let req_vip =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_vip_level")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.sign_online
                        .gain_vip_sign_reward(player, req_vip, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SIGN_GAIN_RECHARGE => {
                    let tier = parse_optional_positive_dto_u32(
                        req.args.first(),
                        "invalid_recharge_sign_tier",
                    )?
                    .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.sign_online
                        .gain_recharge_sign_reward(player, tier, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SUPER_CHECKIN_GET_INFO | "superSign.getInfo" => {
                    Ok(self.sign_online.get_super_checkin_info(uid, now_ts))
                }
                rpc::SUPER_CHECKIN_SIGN | "superSign.sign" => {
                    let default_day = (((now_ts / 86_400) % 30) + 1) as u32;
                    let day =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_day")?
                            .unwrap_or(default_day);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.sign_online
                        .super_checkin_sign(player, day, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::SUPER_CHECKIN_FETCH | "superSign.receiveAccReward" | "superCheckin.fetch" | "superCheckin.gainReward" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.sign_online
                        .super_checkin_fetch_reward(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::ONLINE_GET_INFO | rpc::OPEN_ONLINE_GET_INFO | "online.getOnlineInfo" => {
                    Ok(self.sign_online.get_online_info(&self.players[&uid]))
                }
                rpc::ONLINE_FETCH | rpc::OPEN_ONLINE_RECEIVE | "online.fetchOnlineReward" | "online.recv" => {
                    let tier_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_online_tier")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.sign_online
                        .fetch_online_reward(player, tier_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dailytask.getInfo" | "dailytask.getDailyTaskInfo" => {
                    Ok(self.daily_task.get_info(&self.players[&uid]))
                }
                "dailytask.receiveTask" | "dailytask.complete" | "dailytask.getTaskPrize" => {
                    let task_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_task_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.daily_task
                        .receive_task(player, task_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dailytask.receiveActivePoint" | "dailytask.fetchReward" | "dailytask.receiveActivePrize" => {
                    let score =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_active_score")?
                            .unwrap_or(20);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.daily_task
                        .receive_active_point(player, score, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "dailytask.receiveAllTask" | "dailytask.oneKeyReceive" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.daily_task
                        .receive_all_task(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "task.getAllTask" | "task.getAllMainTasks" | "task.getInfo" => {
                    Ok(self.daily_task.get_all_main_tasks(uid))
                }
                "task.completeMainTask" | "task.complete" => {
                    let tid =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_task_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.daily_task
                        .complete_main_task(player, tid, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "achievements.getShowAchievements" | "achievements.getInfo" => {
                    Ok(self.achievements.get_show_achievements(uid))
                }
                "achievements.getPointRewardInfo" | "achievements.getShowAchievementsPointReward" => {
                    Ok(self.achievements.get_point_reward_info(uid))
                }
                "achievements.receiveAchievementPrize" | "achievements.receivePrize" | "achievements.fetchPrize" => {
                    let aid = parse_optional_positive_dto_u32(
                        req.args.first(),
                        "invalid_achievement_id",
                    )?
                    .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.achievements
                        .receive_achievement_prize(player, aid, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "achievements.receiveAchievementPointPrize" | "achievements.receivePointPrize" => {
                    let box_id =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_box_id")?
                            .unwrap_or(1);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.achievements
                        .receive_achievement_point_prize(player, box_id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "eatChicken.getInfo" => Ok(self.eat_chicken.get_info(uid, now_ts)),
                "eatChicken.eat" | "eatChicken.eatChicken" => {
                    let player = self.players.get_mut(&uid).unwrap();
                    self.eat_chicken
                        .eat_chicken(player, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "recoverReward.getInfo" => Ok(self.find_back.get_info(&self.players[&uid], now_ts)),
                "recoverReward.recover" => {
                    let recover_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_recover_type")?
                            .unwrap_or(1);
                    let id =
                        parse_optional_positive_dto_u32(req.args.get(1), "invalid_recover_id")?
                            .unwrap_or(0);
                    let player = self.players.get_mut(&uid).unwrap();
                    self.find_back
                        .recover(player, recover_type, id, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                "recoverReward.recoverAll" => {
                    let recover_type =
                        parse_optional_positive_dto_u32(req.args.first(), "invalid_recover_type")?
                            .unwrap_or(1);
                    let ids = dto_to_u32_vec(req.args.get(1));
                    let player = self.players.get_mut(&uid).unwrap();
                    self.find_back
                        .recover_all(player, recover_type, &ids, now_ts)
                        .map(|(ret, pushes)| {
                            client_pushes.extend(pushes);
                            ret
                        })
                }
                rpc::ACTIVITY_GET_CONF => Ok(crate::festival_conf::build_activity_conf_dto(now_ts)),

                _ => Err("unsupported_method"),
            }
            })()
        };

        if is_tm {
            for pkt in &mut client_pushes {
                rewrite_push_for_tm(pkt);
            }
            for (_, pkt) in &mut peer_pushes {
                rewrite_push_for_tm(pkt);
            }
        }

        let response = match res {
            Ok(ret) => RpcResponse::ok(req, ret, now_ts),
            Err(code) => RpcResponse::error(req, code, now_ts),
        };

        DispatchOutcome {
            response,
            client_pushes,
            peer_pushes,
        }
    }
}
