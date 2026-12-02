//! Cross-Server Guild (`[tm]CrossGuild.*`, `[tm]CrossGuildNameActivity.*`,
//! `[tm]CrossGuildTech.*`, `[tm]CGCBBoss.getBaseInfo`) stateful engine with
//! seeded NPC guild (`10_001`) and WAL persistence (`gp_cross_guild`).

use std::collections::{BTreeMap, BTreeSet};

use crate::mail::{grant_rewards_to_player, RewardEntry};
use crate::player::PlayerState;
use crate::protocol::{DtoValue, PushPacket};

fn parse_server_id_num(server_id: &str) -> u32 {
    let digits = server_id.strip_prefix("game").unwrap_or(server_id);
    digits.parse::<u32>().unwrap_or(2_900_161)
}

#[derive(Debug, Clone)]
pub struct CrossGuildDynamicEntry {
    pub time: u64,
    pub trend_type: u32,
    pub uname: String,
    pub new_member_type: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct CrossGuildApplyEntry {
    pub qid: u64,
    pub uid: u64,
    pub pid: String,
    pub server_id: u32,
    pub uname: String,
    pub level: u32,
    pub fight_force: u64,
    pub utid: u32,
    pub quality: u32,
    pub dress_id: u32,
    pub avatar_id: u32,
    pub apply_time: u64,
}

#[derive(Debug, Clone)]
pub struct CrossGuildMemberRecord {
    pub uid: u64,
    pub pid: String,
    pub server_id: u32,
    pub uname: String,
    pub level: u32,
    pub fight_force: u64,
    pub utid: u32,
    pub quality: u32,
    pub dress_id: u32,
    pub avatar_id: u32,
    pub member_type: u32,
    pub join_time: u64,
    pub contri_total: u64,
    pub contri_type: u32,
    pub contri_day_bucket: u64,
    pub sign_num: u32,
    pub last_sign_day: u64,
    pub va_reward_type: BTreeSet<u32>,
}

#[derive(Debug, Clone)]
pub struct CrossGuildRecord {
    pub guild_id: u64,
    pub guild_name: String,
    pub guild_level: u32,
    pub curr_exp: u64,
    pub guild_icon: u32,
    pub post: String,
    pub slogan: String,
    pub qq: String,
    pub password: String,
    pub create_time: u64,
    pub create_serverid: u32,
    pub create_pid: String,
    pub leader_uid: u64,
    pub leader_pid: String,
    pub leader_serverid: u32,
    pub leader_name: String,
    pub leader_utid: u32,
    pub leader_level: u32,
    pub contri_num: u32,
    pub contri_day_bucket: u64,
    pub impeach_uids: BTreeSet<u64>,
    pub clan_uname_change_num: u32,
    pub is_npc: bool,
    pub members: BTreeMap<u64, CrossGuildMemberRecord>,
    pub applies: BTreeMap<u64, CrossGuildApplyEntry>,
    pub dynamics: Vec<CrossGuildDynamicEntry>,
    pub next_apply_qid: u64,
    pub state_seq: u64,
}

#[derive(Debug, Clone)]
pub struct CrossGuildEngine {
    guilds: BTreeMap<u64, CrossGuildRecord>,
    player_guild: BTreeMap<u64, u64>,
    rejoin_cd: BTreeMap<u64, u64>,
    applied_guilds: BTreeMap<u64, BTreeSet<u64>>,
    tech_levels: BTreeMap<u64, BTreeMap<u32, u32>>,
    next_guild_id: u64,
}

impl Default for CrossGuildEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CrossGuildEngine {
    pub const BUILD_COST_COPPER: i64 = 500_000_000;
    pub const MEMBER_LIMIT: u32 = 25;
    pub const REJOIN_CD_SECS: u64 = 3_600;
    pub const SIGN_EXP: u64 = 3_000;
    pub const SIGN_REWARD: [(u32, u32); 4] =
        [(19_178, 20), (19_179, 20), (19_180, 10), (19_181, 10)];
    pub const LEVEL_UP_SCORES: [u64; 9] = [
        4_500, 11_700, 21_900, 35_400, 52_500, 73_500, 98_700, 128_400, 162_900,
    ];
    pub const SEEDED_NPC_GUILD_ID: u64 = 10_001;
    pub const MAX_APPLY_PER_PLAYER: usize = 5;

    pub fn new() -> Self {
        let mut engine = Self {
            guilds: BTreeMap::new(),
            player_guild: BTreeMap::new(),
            rejoin_cd: BTreeMap::new(),
            applied_guilds: BTreeMap::new(),
            tech_levels: BTreeMap::new(),
            next_guild_id: 10_002,
        };
        engine.seed_default_npc_guild();
        engine
    }

    fn seed_default_npc_guild(&mut self) {
        if self.guilds.contains_key(&Self::SEEDED_NPC_GUILD_ID) {
            return;
        }
        let npc_uid = 9_010_001u64;
        let mut members = BTreeMap::new();
        members.insert(
            npc_uid,
            CrossGuildMemberRecord {
                uid: npc_uid,
                pid: "npc_10001".to_owned(),
                server_id: 2_900_161,
                uname: "Tào Tháo".to_owned(),
                level: 120,
                fight_force: 500_000,
                utid: 1,
                quality: 5,
                dress_id: 1,
                avatar_id: 0,
                member_type: 1,
                join_time: 1_700_000_000,
                contri_total: 10_000,
                contri_type: 0,
                contri_day_bucket: 0,
                sign_num: 1,
                last_sign_day: 0,
                va_reward_type: BTreeSet::new(),
            },
        );
        self.guilds.insert(
            Self::SEEDED_NPC_GUILD_ID,
            CrossGuildRecord {
                guild_id: Self::SEEDED_NPC_GUILD_ID,
                guild_name: "VôSong".to_owned(),
                guild_level: 5,
                curr_exp: 0,
                guild_icon: 1,
                post: "Chào mừng anh hùng gia nhập Quân Đoàn Liên Server!".to_owned(),
                slogan: "Chiêu mộ anh hùng tứ phương!".to_owned(),
                qq: "0".to_owned(),
                password: "000000".to_owned(),
                create_time: 1_700_000_000,
                create_serverid: 2_900_161,
                create_pid: "npc_10001".to_owned(),
                leader_uid: npc_uid,
                leader_pid: "npc_10001".to_owned(),
                leader_serverid: 2_900_161,
                leader_name: "Tào Tháo".to_owned(),
                leader_utid: 1,
                leader_level: 120,
                contri_num: 0,
                contri_day_bucket: 0,
                impeach_uids: BTreeSet::new(),
                clan_uname_change_num: 0,
                is_npc: true,
                members,
                applies: BTreeMap::new(),
                dynamics: Vec::new(),
                next_apply_qid: 1,
                state_seq: 1,
            },
        );
    }

    fn day_bucket(now_ts: u64) -> u64 {
        now_ts / 86_400
    }

    fn guild_fight_force(guild: &CrossGuildRecord, all_players: &BTreeMap<u64, PlayerState>) -> u64 {
        guild
            .members
            .values()
            .map(|m| {
                all_players
                    .get(&m.uid)
                    .map_or(m.fight_force, |p| p.fight_force())
            })
            .fold(0u64, u64::saturating_add)
    }

    fn build_guild_info_dto(
        guild: &CrossGuildRecord,
        member: &CrossGuildMemberRecord,
        all_players: &BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        let day = Self::day_bucket(now_ts);
        let contri_num = if guild.contri_day_bucket == day {
            guild.contri_num
        } else {
            0
        };
        let ff = Self::guild_fight_force(guild, all_players);
        let is_first_login = member.last_sign_day != day;
        let va_info = DtoValue::map([(
            "1",
            DtoValue::map([
                ("level", DtoValue::from(guild.guild_level)),
                ("progress", DtoValue::from(guild.curr_exp)),
            ]),
        )]);
        DtoValue::map([
            ("guild_id", DtoValue::from(guild.guild_id)),
            ("guild_name", DtoValue::from(guild.guild_name.as_str())),
            ("guild_level", DtoValue::from(guild.guild_level)),
            ("post", DtoValue::from(guild.post.as_str())),
            ("slogan", DtoValue::from(guild.slogan.as_str())),
            ("curr_exp", DtoValue::from(guild.curr_exp)),
            ("member_num", DtoValue::from(guild.members.len() as u32)),
            ("member_limit", DtoValue::from(Self::MEMBER_LIMIT)),
            ("contri_num", DtoValue::from(contri_num)),
            (
                "impeach_num",
                DtoValue::from(guild.impeach_uids.len() as u32),
            ),
            ("leader_name", DtoValue::from(guild.leader_name.as_str())),
            ("is_first_login", DtoValue::from(is_first_login)),
            ("qq", DtoValue::from(guild.qq.as_str())),
            ("guild_icon", DtoValue::from(guild.guild_icon)),
            ("fight_force", DtoValue::from(ff)),
            ("box_progress", DtoValue::from(0u32)),
            ("box_task", DtoValue::Map(BTreeMap::new())),
            ("box_status", DtoValue::Map(BTreeMap::new())),
            ("join_cross_guild_war", DtoValue::from(true)),
            ("create_serverid", DtoValue::from(guild.create_serverid)),
            ("create_pid", DtoValue::from(guild.create_pid.as_str())),
            ("leader_serverid", DtoValue::from(guild.leader_serverid)),
            ("leader_pid", DtoValue::from(guild.leader_pid.as_str())),
            ("leader_utid", DtoValue::from(guild.leader_utid)),
            ("leader_level", DtoValue::from(guild.leader_level)),
            ("create_time", DtoValue::from(guild.create_time)),
            ("status", DtoValue::from(1u32)),
            ("contri_time", DtoValue::from(now_ts)),
            ("fight_force_time", DtoValue::from(now_ts)),
            (
                "clan_uname_change_num",
                DtoValue::from(guild.clan_uname_change_num),
            ),
            ("va_info", va_info),
        ])
    }

    fn build_member_info_dto(
        guild: &CrossGuildRecord,
        member: &CrossGuildMemberRecord,
        rejoin_cd: u64,
        all_players: &BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        let day = Self::day_bucket(now_ts);
        let contri_num = if guild.contri_day_bucket == day {
            guild.contri_num
        } else {
            0
        };
        let contri_type = if member.contri_day_bucket == day {
            member.contri_type
        } else {
            0
        };
        let can_sign = member.last_sign_day != day;
        let va_reward: Vec<DtoValue> = member
            .va_reward_type
            .iter()
            .copied()
            .map(DtoValue::from)
            .collect();
        let ff = Self::guild_fight_force(guild, all_players);
        DtoValue::map([
            ("uid", DtoValue::from(member.uid)),
            ("pid", DtoValue::from(member.pid.as_str())),
            ("server_id", DtoValue::from(member.server_id)),
            ("guild_id", DtoValue::from(guild.guild_id)),
            ("guild_name", DtoValue::from(guild.guild_name.as_str())),
            ("guild_level", DtoValue::from(guild.guild_level)),
            ("join_time", DtoValue::from(member.join_time)),
            ("contri_total", DtoValue::from(member.contri_total)),
            ("contri_type", DtoValue::from(contri_type)),
            ("guild_progress", DtoValue::from(guild.curr_exp)),
            ("va_reward_type", DtoValue::Array(va_reward)),
            ("contri_num", DtoValue::from(contri_num)),
            ("member_limit", DtoValue::from(Self::MEMBER_LIMIT)),
            ("can_sign", DtoValue::from(can_sign)),
            ("is_first_login", DtoValue::from(can_sign)),
            ("member_type", DtoValue::from(member.member_type)),
            ("rejoin_cd", DtoValue::from(rejoin_cd)),
            ("member_num", DtoValue::from(guild.members.len() as u32)),
            ("guild_icon", DtoValue::from(guild.guild_icon)),
            ("fight_force", DtoValue::from(ff)),
            ("box_progress", DtoValue::from(0u32)),
            ("box_task", DtoValue::Map(BTreeMap::new())),
            ("box_status", DtoValue::Map(BTreeMap::new())),
            ("join_cross_guild_war", DtoValue::from(true)),
            ("create_time", DtoValue::from(guild.create_time)),
        ])
    }

    pub fn sync_players(&self, all_players: &mut BTreeMap<u64, PlayerState>) {
        for p in all_players.values_mut() {
            if let Some(guild) = self.player_guild.get(&p.uid).and_then(|gid| self.guilds.get(gid)) {
                p.cross_guild_id = guild.guild_id;
                p.cross_guild_name = guild.guild_name.clone();
                p.cross_guild_level = guild.guild_level;
                p.cross_guild_icon = guild.guild_icon;
            } else {
                p.cross_guild_id = 0;
                p.cross_guild_name.clear();
                p.cross_guild_level = 1;
                p.cross_guild_icon = 1;
            }
        }
    }

    pub fn get_guild_for_player(&self, uid: u64) -> Option<&CrossGuildRecord> {
        let gid = self.player_guild.get(&uid)?;
        self.guilds.get(gid)
    }

    pub fn all_guilds(&self) -> &BTreeMap<u64, CrossGuildRecord> {
        &self.guilds
    }

    pub fn get_guild_list(
        &self,
        uid: u64,
        offset: usize,
        limit: usize,
        name_filter: Option<&str>,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let query = name_filter.map(str::trim).unwrap_or("");
        let query_lower = query.to_lowercase();
        let applied = self.applied_guilds.get(&uid);
        let filtered: Vec<&CrossGuildRecord> = self
            .guilds
            .values()
            .filter(|g| {
                query_lower.is_empty() || g.guild_name.to_lowercase().contains(&query_lower)
            })
            .collect();
        let total_count = filtered.len() as u32;
        let lim = limit.clamp(1, 50);
        let rows: Vec<DtoValue> = filtered
            .into_iter()
            .skip(offset)
            .take(lim)
            .map(|g| {
                let is_applied = applied.is_some_and(|s| s.contains(&g.guild_id));
                DtoValue::map([
                    ("guild_id", DtoValue::from(g.guild_id)),
                    ("guild_name", DtoValue::from(g.guild_name.as_str())),
                    ("guild_level", DtoValue::from(g.guild_level)),
                    ("guild_icon", DtoValue::from(g.guild_icon)),
                    ("leader_name", DtoValue::from(g.leader_name.as_str())),
                    ("member_num", DtoValue::from(g.members.len() as u32)),
                    ("member_limit", DtoValue::from(Self::MEMBER_LIMIT)),
                    ("slogan", DtoValue::from(g.slogan.as_str())),
                    ("isApplied", DtoValue::from(is_applied)),
                    (
                        "fight_force",
                        DtoValue::from(Self::guild_fight_force(g, all_players)),
                    ),
                    ("server_id", DtoValue::from(g.leader_serverid)),
                ])
            })
            .collect();

        DtoValue::map([
            ("data", DtoValue::Array(rows)),
            ("count", DtoValue::from(total_count)),
            ("offset", DtoValue::from(offset as u32)),
        ])
    }

    pub fn apply_guild(&mut self, player: &PlayerState, guild_id: u64, now_ts: u64) -> DtoValue {
        if self.player_guild.contains_key(&player.uid) {
            return DtoValue::from("hadJoined");
        }
        if self.rejoin_cd.get(&player.uid).copied().unwrap_or(0) > now_ts {
            return DtoValue::from("joincd");
        }
        if !self.guilds.contains_key(&guild_id) {
            return DtoValue::from("not_exist");
        }
        if self
            .applied_guilds
            .get(&player.uid)
            .is_some_and(|s| s.contains(&guild_id))
        {
            return DtoValue::from("ok");
        }
        if self
            .applied_guilds
            .get(&player.uid)
            .map_or(0, BTreeSet::len)
            >= Self::MAX_APPLY_PER_PLAYER
        {
            return DtoValue::from("applyCountLimit");
        }
        let sid = parse_server_id_num(&player.server_id);
        let guild = self.guilds.get_mut(&guild_id).expect("checked");
        let qid = guild.next_apply_qid.max(1);
        guild.next_apply_qid = qid + 1;
        guild.state_seq = guild.state_seq.saturating_add(1);
        guild.applies.insert(
            qid,
            CrossGuildApplyEntry {
                qid,
                uid: player.uid,
                pid: player.pid.clone(),
                server_id: sid,
                uname: player.uname.clone(),
                level: player.level.max(1),
                fight_force: player.fight_force(),
                utid: player.utid.max(1),
                quality: player.quality.max(2),
                dress_id: player.dress_id.max(1),
                avatar_id: player.avatar_id,
                apply_time: now_ts,
            },
        );
        self.applied_guilds
            .entry(player.uid)
            .or_default()
            .insert(guild_id);
        DtoValue::from("ok")
    }

    pub fn cancel_apply(&mut self, uid: u64, guild_id: u64) -> DtoValue {
        if let Some(set) = self.applied_guilds.get_mut(&uid) {
            set.remove(&guild_id);
        }
        if let Some(guild) = self.guilds.get_mut(&guild_id) {
            guild.applies.retain(|_, a| a.uid != uid);
            guild.state_seq = guild.state_seq.saturating_add(1);
        }
        DtoValue::from("ok")
    }

    pub fn create_guild(
        &mut self,
        player: &mut PlayerState,
        raw_name: &str,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if self.player_guild.contains_key(&player.uid) {
            return Ok((
                DtoValue::map([("ret", DtoValue::from("exceed"))]),
                Vec::new(),
            ));
        }
        if self.rejoin_cd.get(&player.uid).copied().unwrap_or(0) > now_ts {
            return Ok((
                DtoValue::map([("ret", DtoValue::from("joincd"))]),
                Vec::new(),
            ));
        }
        let name = raw_name.trim();
        if name.is_empty() {
            return Ok((
                DtoValue::map([("ret", DtoValue::from("blank"))]),
                Vec::new(),
            ));
        }
        if name.chars().count() > 6 {
            return Ok((
                DtoValue::map([("ret", DtoValue::from("input_length_over"))]),
                Vec::new(),
            ));
        }
        if self
            .guilds
            .values()
            .any(|g| g.guild_name.eq_ignore_ascii_case(name))
        {
            return Ok((
                DtoValue::map([("ret", DtoValue::from("used"))]),
                Vec::new(),
            ));
        }
        if player.copper < Self::BUILD_COST_COPPER {
            return Err("insufficient_currency:copper");
        }
        player.copper -= Self::BUILD_COST_COPPER;

        let gid = self.next_guild_id.max(10_002);
        self.next_guild_id = gid + 1;
        let sid = parse_server_id_num(&player.server_id);
        let ff = player.fight_force();
        let member = CrossGuildMemberRecord {
            uid: player.uid,
            pid: player.pid.clone(),
            server_id: sid,
            uname: player.uname.clone(),
            level: player.level.max(1),
            fight_force: ff,
            utid: player.utid.max(1),
            quality: player.quality.max(2),
            dress_id: player.dress_id.max(1),
            avatar_id: player.avatar_id,
            member_type: 1,
            join_time: now_ts,
            contri_total: 0,
            contri_type: 0,
            contri_day_bucket: 0,
            sign_num: 0,
            last_sign_day: 0,
            va_reward_type: BTreeSet::new(),
        };
        let mut members = BTreeMap::new();
        members.insert(player.uid, member.clone());
        let guild = CrossGuildRecord {
            guild_id: gid,
            guild_name: name.to_owned(),
            guild_level: 1,
            curr_exp: 0,
            guild_icon: 1,
            post: String::new(),
            slogan: String::new(),
            qq: "0".to_owned(),
            password: "000000".to_owned(),
            create_time: now_ts,
            create_serverid: sid,
            create_pid: player.pid.clone(),
            leader_uid: player.uid,
            leader_pid: player.pid.clone(),
            leader_serverid: sid,
            leader_name: player.uname.clone(),
            leader_utid: player.utid.max(1),
            leader_level: player.level.max(1),
            contri_num: 0,
            contri_day_bucket: 0,
            impeach_uids: BTreeSet::new(),
            clan_uname_change_num: 0,
            is_npc: false,
            members,
            applies: BTreeMap::new(),
            dynamics: vec![CrossGuildDynamicEntry {
                time: now_ts,
                trend_type: 101,
                uname: player.uname.clone(),
                new_member_type: None,
            }],
            next_apply_qid: 1,
            state_seq: 1,
        };
        if let Some(applied) = self.applied_guilds.remove(&player.uid) {
            for agid in applied {
                if let Some(og) = self.guilds.get_mut(&agid) {
                    og.applies.retain(|_, a| a.uid != player.uid);
                }
            }
        }
        self.player_guild.insert(player.uid, gid);
        player.cross_guild_id = gid;
        player.cross_guild_name = guild.guild_name.clone();
        player.cross_guild_level = guild.guild_level;
        player.cross_guild_icon = guild.guild_icon;

        let mut single_player = BTreeMap::new();
        single_player.insert(player.uid, player.clone());
        let info_dto = Self::build_member_info_dto(&guild, &member, 0, &single_player, now_ts);
        self.guilds.insert(gid, guild);

        let pushes = vec![PlayerState::build_user_update_push(
            [
                ("copper", DtoValue::from(player.copper)),
                ("cross_guild_id", DtoValue::from(gid)),
                ("tm_cross_guild_id", DtoValue::from(gid)),
            ],
            now_ts,
        )];
        Ok((
            DtoValue::map([("ret", DtoValue::from("ok")), ("info", info_dto)]),
            pushes,
        ))
    }

    pub fn get_guild_info(
        &self,
        uid: u64,
        all_players: &BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        let Some(gid) = self.player_guild.get(&uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get(gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(member) = guild.members.get(&uid) else {
            return DtoValue::from("not_In_Guild");
        };
        Self::build_guild_info_dto(guild, member, all_players, now_ts)
    }

    pub fn get_member_info(
        &self,
        caller_uid: u64,
        target_sid: Option<u32>,
        target_pid: Option<&str>,
        all_players: &BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        let Some(gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get(gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let member = if let Some(pid) = target_pid.filter(|s| !s.is_empty()) {
            guild
                .members
                .values()
                .find(|m| m.pid == pid && target_sid.is_none_or(|sid| m.server_id == sid))
                .or_else(|| guild.members.get(&caller_uid))
        } else {
            guild.members.get(&caller_uid)
        };
        let Some(member) = member else {
            return DtoValue::from("not_In_Guild");
        };
        let cd = self.rejoin_cd.get(&member.uid).copied().unwrap_or(0);
        Self::build_member_info_dto(guild, member, cd, all_players, now_ts)
    }

    pub fn get_guild_apply_list(&self, uid: u64, offset: usize, limit: usize) -> DtoValue {
        let Some(gid) = self.player_guild.get(&uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get(gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let count = guild.applies.len() as u32;
        let lim = limit.clamp(1, 50);
        let mut data_map = BTreeMap::new();
        for (qid, entry) in guild.applies.iter().skip(offset).take(lim) {
            data_map.insert(
                qid.to_string(),
                DtoValue::map([
                    ("qid", DtoValue::from(*qid)),
                    ("uid", DtoValue::from(entry.uid)),
                    ("pid", DtoValue::from(entry.pid.as_str())),
                    ("server_id", DtoValue::from(entry.server_id)),
                    ("uname", DtoValue::from(entry.uname.as_str())),
                    ("level", DtoValue::from(entry.level)),
                    ("fight_force", DtoValue::from(entry.fight_force)),
                    ("utid", DtoValue::from(entry.utid)),
                    ("quality", DtoValue::from(entry.quality)),
                    ("dress_id", DtoValue::from(entry.dress_id)),
                    ("avatar_id", DtoValue::from(entry.avatar_id)),
                    ("status", DtoValue::from(1u32)),
                ]),
            );
        }
        DtoValue::map([
            ("data", DtoValue::Map(data_map)),
            ("count", DtoValue::from(count)),
            ("offset", DtoValue::from(offset as u32)),
        ])
    }

    pub fn get_member_list(
        &self,
        uid: u64,
        offset: usize,
        limit: usize,
        all_players: &BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        let Some(gid) = self.player_guild.get(&uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get(gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let day = Self::day_bucket(now_ts);
        let count = guild.members.len() as u32;
        let lim = limit.clamp(1, 50);
        let rows: Vec<DtoValue> = guild
            .members
            .values()
            .skip(offset)
            .take(lim)
            .map(|m| {
                let p_opt = all_players.get(&m.uid);
                let uname = p_opt.map_or(m.uname.as_str(), |p| p.uname.as_str());
                let level = p_opt.map_or(m.level, |p| p.level.max(1));
                let ff = p_opt.map_or(m.fight_force, |p| p.fight_force());
                let utid = p_opt.map_or(m.utid, |p| p.utid.max(1));
                let dress_id = p_opt.map_or(m.dress_id, |p| p.dress_id.max(1));
                let avatar_id = p_opt.map_or(m.avatar_id, |p| p.avatar_id);
                let contri_type = if m.contri_day_bucket == day {
                    m.contri_type
                } else {
                    0
                };
                DtoValue::map([
                    ("uid", DtoValue::from(m.uid)),
                    ("pid", DtoValue::from(m.pid.as_str())),
                    ("server_id", DtoValue::from(m.server_id)),
                    ("uname", DtoValue::from(uname)),
                    ("level", DtoValue::from(level)),
                    ("fight_force", DtoValue::from(ff)),
                    ("utid", DtoValue::from(utid)),
                    ("quality", DtoValue::from(m.quality)),
                    ("dress_id", DtoValue::from(dress_id)),
                    ("avatar_id", DtoValue::from(avatar_id)),
                    ("member_type", DtoValue::from(m.member_type)),
                    ("contri_type", DtoValue::from(contri_type)),
                    ("contri_total", DtoValue::from(m.contri_total)),
                    ("sign_num", DtoValue::from(m.sign_num)),
                    ("can_sign", DtoValue::from(m.last_sign_day != day)),
                    ("status", DtoValue::from(1u32)),
                    ("logoff_time", DtoValue::from(now_ts)),
                ])
            })
            .collect();
        DtoValue::map([
            ("data", DtoValue::Array(rows)),
            ("count", DtoValue::from(count)),
            ("offset", DtoValue::from(offset as u32)),
        ])
    }

    pub fn get_dynamic_list(&self, uid: u64) -> DtoValue {
        let Some(gid) = self.player_guild.get(&uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get(gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let rows: Vec<DtoValue> = guild
            .dynamics
            .iter()
            .rev()
            .take(50)
            .map(|d| {
                let mut info_map = BTreeMap::new();
                info_map.insert("time".to_owned(), DtoValue::from(d.time));
                info_map.insert("type".to_owned(), DtoValue::from(d.trend_type));
                info_map.insert("uname".to_owned(), DtoValue::from(d.uname.as_str()));
                if let Some(nt) = d.new_member_type {
                    info_map.insert(
                        "setMember".to_owned(),
                        DtoValue::map([("type", DtoValue::map([("newType", DtoValue::from(nt))]))]),
                    );
                }
                DtoValue::map([
                    ("user", DtoValue::map([("uname", DtoValue::from(d.uname.as_str()))])),
                    ("info", DtoValue::Map(info_map)),
                ])
            })
            .collect();
        DtoValue::Array(rows)
    }

    pub fn sign(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let Some(&gid) = self.player_guild.get(&player.uid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        let day = Self::day_bucket(now_ts);
        let Some(member) = guild.members.get(&player.uid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        if member.last_sign_day == day {
            return Ok((DtoValue::from("signed"), Vec::new()));
        }

        let rewards: Vec<RewardEntry> = Self::SIGN_REWARD
            .iter()
            .map(|&(tid, qty)| RewardEntry::Item { tid, qty })
            .collect();
        let mut staged_player = player.clone();
        let mut pushes = grant_rewards_to_player(&mut staged_player, &rewards, now_ts)?;

        let member = guild.members.get_mut(&staged_player.uid).expect("checked above");
        member.last_sign_day = day;
        member.sign_num += 1;
        guild.curr_exp = guild.curr_exp.saturating_add(Self::SIGN_EXP);
        while guild.guild_level < 10 {
            let idx = (guild.guild_level - 1) as usize;
            let Some(&req) = Self::LEVEL_UP_SCORES.get(idx) else {
                break;
            };
            if guild.curr_exp >= req {
                guild.curr_exp -= req;
                guild.guild_level += 1;
            } else {
                break;
            }
        }
        let new_lv = guild.guild_level;
        staged_player.cross_guild_level = new_lv;
        guild.dynamics.push(CrossGuildDynamicEntry {
            time: now_ts,
            trend_type: 3,
            uname: staged_player.uname.clone(),
            new_member_type: None,
        });
        guild.state_seq = guild.state_seq.saturating_add(1);
        *player = staged_player;

        pushes.push(PushPacket::new(
            "re.crossGuild.sign",
            DtoValue::map([("newLv", DtoValue::from(new_lv))]),
            now_ts,
        ));
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn quit_guild(
        &mut self,
        player: &mut PlayerState,
        all_players: &mut BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&player.uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let is_sole_leader = self.guilds.get(&gid).is_some_and(|g| {
            g.members
                .get(&player.uid)
                .is_some_and(|m| m.member_type == 1)
                && g.members.len() <= 1
        });
        if is_sole_leader {
            return self.dismiss_internal(player.uid, Some(player), all_players, now_ts);
        }
        let is_leader = self
            .guilds
            .get(&gid)
            .and_then(|g| g.members.get(&player.uid))
            .is_some_and(|m| m.member_type == 1);
        if is_leader {
            return DtoValue::from("leader");
        }
        if let Some(guild) = self.guilds.get_mut(&gid) {
            guild.members.remove(&player.uid);
            guild.impeach_uids.remove(&player.uid);
            guild.dynamics.push(CrossGuildDynamicEntry {
                time: now_ts,
                trend_type: 102,
                uname: player.uname.clone(),
                new_member_type: None,
            });
            guild.state_seq = guild.state_seq.saturating_add(1);
        }
        self.player_guild.remove(&player.uid);
        self.rejoin_cd
            .insert(player.uid, now_ts + Self::REJOIN_CD_SECS);
        player.cross_guild_id = 0;
        player.cross_guild_name.clear();
        player.cross_guild_level = 1;
        player.cross_guild_icon = 1;
        if let Some(p) = all_players.get_mut(&player.uid) {
            p.cross_guild_id = 0;
            p.cross_guild_name.clear();
            p.cross_guild_level = 1;
            p.cross_guild_icon = 1;
        }
        DtoValue::from("ok")
    }

    pub fn dismiss(
        &mut self,
        uid: u64,
        all_players: &mut BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        self.dismiss_internal(uid, None, all_players, now_ts)
    }

    fn dismiss_internal(
        &mut self,
        uid: u64,
        caller_opt: Option<&mut PlayerState>,
        all_players: &mut BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let is_leader = self
            .guilds
            .get(&gid)
            .and_then(|g| g.members.get(&uid))
            .is_some_and(|m| m.member_type == 1);
        if !is_leader {
            return DtoValue::from("no privilege");
        }
        if let Some(guild) = self.guilds.remove(&gid) {
            let cd = now_ts + Self::REJOIN_CD_SECS;
            for member_uid in guild.members.keys() {
                self.player_guild.remove(member_uid);
                self.rejoin_cd.insert(*member_uid, cd);
                if let Some(p) = all_players.get_mut(member_uid) {
                    p.cross_guild_id = 0;
                    p.cross_guild_name.clear();
                    p.cross_guild_level = 1;
                    p.cross_guild_icon = 1;
                }
            }
        }
        if let Some(caller) = caller_opt {
            caller.cross_guild_id = 0;
            caller.cross_guild_name.clear();
            caller.cross_guild_level = 1;
            caller.cross_guild_icon = 1;
        }
        for set in self.applied_guilds.values_mut() {
            set.remove(&gid);
        }
        DtoValue::from("ok")
    }

    pub fn agree_apply(
        &mut self,
        caller_uid: u64,
        qid: u64,
        all_players: &mut BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> (DtoValue, Vec<(u64, PushPacket)>) {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return (DtoValue::from("not_In_Guild"), Vec::new());
        };
        let caller_type = self
            .guilds
            .get(&gid)
            .and_then(|g| g.members.get(&caller_uid))
            .map_or(0, |m| m.member_type);
        if caller_type != 1 && caller_type != 2 {
            return (DtoValue::from("no privilege"), Vec::new());
        }
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return (DtoValue::from("not_In_Guild"), Vec::new());
        };
        if guild.members.len() >= Self::MEMBER_LIMIT as usize {
            return (DtoValue::from("exceed"), Vec::new());
        }
        let Some(entry) = guild.applies.remove(&qid) else {
            return (DtoValue::from("try again"), Vec::new());
        };
        if self.player_guild.contains_key(&entry.uid) {
            return (DtoValue::from("userHaveJoined"), Vec::new());
        }
        let member = CrossGuildMemberRecord {
            uid: entry.uid,
            pid: entry.pid.clone(),
            server_id: entry.server_id,
            uname: entry.uname.clone(),
            level: entry.level,
            fight_force: entry.fight_force,
            utid: entry.utid,
            quality: entry.quality,
            dress_id: entry.dress_id,
            avatar_id: entry.avatar_id,
            member_type: 3,
            join_time: now_ts,
            contri_total: 0,
            contri_type: 0,
            contri_day_bucket: 0,
            sign_num: 0,
            last_sign_day: 0,
            va_reward_type: BTreeSet::new(),
        };
        guild.members.insert(entry.uid, member.clone());
        guild.dynamics.push(CrossGuildDynamicEntry {
            time: now_ts,
            trend_type: 101,
            uname: entry.uname.clone(),
            new_member_type: None,
        });
        guild.state_seq = guild.state_seq.saturating_add(1);
        let gname = guild.guild_name.clone();
        let glevel = guild.guild_level;
        let gicon = guild.guild_icon;
        let mem_dto = Self::build_member_info_dto(guild, &member, 0, all_players, now_ts);

        self.player_guild.insert(entry.uid, gid);
        if let Some(applied) = self.applied_guilds.remove(&entry.uid) {
            for agid in applied {
                if agid != gid {
                    if let Some(og) = self.guilds.get_mut(&agid) {
                        og.applies.retain(|_, a| a.uid != entry.uid);
                    }
                }
            }
        }
        if let Some(tp) = all_players.get_mut(&entry.uid) {
            tp.cross_guild_id = gid;
            tp.cross_guild_name = gname;
            tp.cross_guild_level = glevel;
            tp.cross_guild_icon = gicon;
        }
        let peer_push = vec![(
            entry.uid,
            PushPacket::new("re.crossGuild.refresh_member", mem_dto, now_ts),
        )];
        (DtoValue::from("ok"), peer_push)
    }

    pub fn refuse_apply(&mut self, caller_uid: u64, qid: u64) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let caller_type = guild
            .members
            .get(&caller_uid)
            .map_or(0, |m| m.member_type);
        if caller_type != 1 && caller_type != 2 {
            return DtoValue::from("no privilege");
        }
        if let Some(entry) = guild.applies.remove(&qid) {
            guild.state_seq = guild.state_seq.saturating_add(1);
            if let Some(set) = self.applied_guilds.get_mut(&entry.uid) {
                set.remove(&gid);
            }
        }
        DtoValue::from("ok")
    }

    pub fn refuse_all_apply(&mut self, caller_uid: u64) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let caller_type = guild
            .members
            .get(&caller_uid)
            .map_or(0, |m| m.member_type);
        if caller_type != 1 && caller_type != 2 {
            return DtoValue::from("no privilege");
        }
        let uids: Vec<u64> = guild.applies.values().map(|a| a.uid).collect();
        guild.applies.clear();
        guild.state_seq = guild.state_seq.saturating_add(1);
        for u in uids {
            if let Some(set) = self.applied_guilds.get_mut(&u) {
                set.remove(&gid);
            }
        }
        DtoValue::from("ok")
    }

    pub fn kick_member(
        &mut self,
        caller_uid: u64,
        target_sid: u32,
        target_pid: &str,
        all_players: &mut BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> (DtoValue, Vec<(u64, PushPacket)>) {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return (DtoValue::from("not_In_Guild"), Vec::new());
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return (DtoValue::from("not_In_Guild"), Vec::new());
        };
        let caller_type = guild
            .members
            .get(&caller_uid)
            .map_or(0, |m| m.member_type);
        if caller_type != 1 && caller_type != 2 {
            return (DtoValue::from("no privilege"), Vec::new());
        }
        let target_uid = guild
            .members
            .values()
            .find(|m| m.pid == target_pid && (target_sid == 0 || m.server_id == target_sid))
            .map(|m| m.uid);
        let Some(t_uid) = target_uid else {
            return (DtoValue::from("other_not_In_Guild"), Vec::new());
        };
        let target_type = guild.members.get(&t_uid).map_or(3, |m| m.member_type);
        if target_type == 1 {
            return (DtoValue::from("kick leader"), Vec::new());
        }
        if caller_type == 2 && target_type == 2 {
            return (DtoValue::from("vice_kick_vice"), Vec::new());
        }
        let removed = guild.members.remove(&t_uid).expect("checked");
        guild.impeach_uids.remove(&t_uid);
        guild.dynamics.push(CrossGuildDynamicEntry {
            time: now_ts,
            trend_type: 103,
            uname: removed.uname.clone(),
            new_member_type: None,
        });
        guild.state_seq = guild.state_seq.saturating_add(1);
        self.player_guild.remove(&t_uid);
        self.rejoin_cd.insert(t_uid, now_ts + Self::REJOIN_CD_SECS);
        if let Some(tp) = all_players.get_mut(&t_uid) {
            tp.cross_guild_id = 0;
            tp.cross_guild_name.clear();
            tp.cross_guild_level = 1;
            tp.cross_guild_icon = 1;
        }
        let push = PushPacket::new(
            "re.crossGuild.refresh_member",
            DtoValue::map([
                ("pid", DtoValue::from(removed.pid)),
                ("server_id", DtoValue::from(removed.server_id)),
                ("guild_id", DtoValue::from(0u32)),
            ]),
            now_ts,
        );
        (DtoValue::from("ok"), vec![(t_uid, push)])
    }

    pub fn set_member_type(
        &mut self,
        caller_uid: u64,
        target_sid: u32,
        target_pid: &str,
        new_type: u32,
        now_ts: u64,
    ) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let caller_type = guild
            .members
            .get(&caller_uid)
            .map_or(0, |m| m.member_type);
        if caller_type != 1 && caller_type != 2 {
            return DtoValue::from("no privilege");
        }
        if !(2..=4).contains(&new_type) {
            return DtoValue::from("wrongId");
        }
        let target_uid = guild
            .members
            .values()
            .find(|m| m.pid == target_pid && (target_sid == 0 || m.server_id == target_sid))
            .map(|m| m.uid);
        let Some(t_uid) = target_uid else {
            return DtoValue::from("other_not_In_Guild");
        };
        let cur_type = guild.members[&t_uid].member_type;
        if cur_type == new_type {
            return DtoValue::from("type_same");
        }
        let t_uname = guild.members[&t_uid].uname.clone();
        if let Some(tm) = guild.members.get_mut(&t_uid) {
            tm.member_type = new_type;
        }
        guild.dynamics.push(CrossGuildDynamicEntry {
            time: now_ts,
            trend_type: 105,
            uname: t_uname,
            new_member_type: Some(new_type),
        });
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn trans_president(
        &mut self,
        caller_uid: u64,
        target_sid: u32,
        target_pid: &str,
        now_ts: u64,
    ) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        if guild
            .members
            .get(&caller_uid)
            .is_none_or(|m| m.member_type != 1)
        {
            return DtoValue::from("no privilege");
        }
        let target_uid = guild
            .members
            .values()
            .find(|m| m.pid == target_pid && (target_sid == 0 || m.server_id == target_sid))
            .map(|m| m.uid);
        let Some(t_uid) = target_uid else {
            return DtoValue::from("other_not_In_Guild");
        };
        if t_uid == caller_uid {
            return DtoValue::from("ok");
        }
        if let Some(cm) = guild.members.get_mut(&caller_uid) {
            cm.member_type = 3;
        }
        let (l_pid, l_sid, l_name, l_utid, l_lv) = {
            let tm = guild.members.get_mut(&t_uid).expect("checked");
            tm.member_type = 1;
            (
                tm.pid.clone(),
                tm.server_id,
                tm.uname.clone(),
                tm.utid,
                tm.level,
            )
        };
        guild.leader_uid = t_uid;
        guild.leader_pid = l_pid;
        guild.leader_serverid = l_sid;
        guild.leader_name = l_name.clone();
        guild.leader_utid = l_utid;
        guild.leader_level = l_lv;
        guild.impeach_uids.clear();
        guild.dynamics.push(CrossGuildDynamicEntry {
            time: now_ts,
            trend_type: 107,
            uname: l_name,
            new_member_type: None,
        });
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn impeach(&mut self, caller_uid: u64, now_ts: u64) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        if guild.leader_uid == caller_uid {
            return DtoValue::from("impeachSelf");
        }
        if !guild.impeach_uids.insert(caller_uid) {
            return DtoValue::from("haveImpeached");
        }
        if guild.impeach_uids.len() >= 3 {
            let old_leader = guild.leader_uid;
            if let Some(om) = guild.members.get_mut(&old_leader) {
                om.member_type = 3;
            }
            if let Some(nm) = guild.members.get_mut(&caller_uid) {
                nm.member_type = 1;
                guild.leader_uid = caller_uid;
                guild.leader_pid = nm.pid.clone();
                guild.leader_serverid = nm.server_id;
                guild.leader_name = nm.uname.clone();
                guild.leader_utid = nm.utid;
                guild.leader_level = nm.level;
                guild.dynamics.push(CrossGuildDynamicEntry {
                    time: now_ts,
                    trend_type: 104,
                    uname: nm.uname.clone(),
                    new_member_type: None,
                });
            }
            guild.impeach_uids.clear();
        }
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn modify_post(&mut self, caller_uid: u64, post: &str) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let mt = guild
            .members
            .get(&caller_uid)
            .map_or(0, |m| m.member_type);
        if mt != 1 && mt != 2 {
            return DtoValue::from("no privilege");
        }
        guild.post = post.chars().take(40).collect();
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn modify_slogan(&mut self, caller_uid: u64, slogan: &str) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        let mt = guild
            .members
            .get(&caller_uid)
            .map_or(0, |m| m.member_type);
        if mt != 1 && mt != 2 {
            return DtoValue::from("no privilege");
        }
        guild.slogan = slogan.chars().take(20).collect();
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn modify_qq(&mut self, caller_uid: u64, qq: &str) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        if guild
            .members
            .get(&caller_uid)
            .is_none_or(|m| m.member_type != 1)
        {
            return DtoValue::from("no privilege");
        }
        let trimmed = qq.trim();
        if trimmed.is_empty() || trimmed.len() > 13 || !trimmed.chars().all(|c| c.is_ascii_digit()) {
            return DtoValue::from("input_error");
        }
        guild.qq = trimmed.to_owned();
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn modify_icon(&mut self, caller_uid: u64, icon_id: u32) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        if guild
            .members
            .get(&caller_uid)
            .is_none_or(|m| m.member_type != 1)
        {
            return DtoValue::from("no privilege");
        }
        guild.guild_icon = icon_id.max(1);
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn modify_pass_wd(&mut self, caller_uid: u64, old_pw: &str, new_pw: &str) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&caller_uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return DtoValue::from("not_In_Guild");
        };
        if guild
            .members
            .get(&caller_uid)
            .is_none_or(|m| m.member_type != 1)
        {
            return DtoValue::from("no privilege");
        }
        if guild.password != old_pw {
            return DtoValue::from("passWdError");
        }
        if new_pw.len() != 6 || !new_pw.chars().all(|c| c.is_ascii_digit()) {
            return DtoValue::from("input_error");
        }
        guild.password = new_pw.to_owned();
        guild.state_seq = guild.state_seq.saturating_add(1);
        DtoValue::from("ok")
    }

    pub fn modify_name(
        &mut self,
        caller: &mut PlayerState,
        new_name: &str,
        password: &str,
        now_ts: u64,
    ) -> (DtoValue, Vec<PushPacket>) {
        let Some(&gid) = self.player_guild.get(&caller.uid) else {
            return (DtoValue::from("not_In_Guild"), Vec::new());
        };
        let is_leader = self
            .guilds
            .get(&gid)
            .and_then(|g| g.members.get(&caller.uid))
            .is_some_and(|m| m.member_type == 1);
        if !is_leader {
            return (DtoValue::from("no privilege"), Vec::new());
        }
        let pw_ok = self
            .guilds
            .get(&gid)
            .is_some_and(|g| g.password == password);
        if !pw_ok {
            return (DtoValue::from("passWdError"), Vec::new());
        }
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return (DtoValue::from("blank"), Vec::new());
        }
        if trimmed.chars().count() > 6 {
            return (DtoValue::from("input_length_over"), Vec::new());
        }
        if self
            .guilds
            .values()
            .any(|g| g.guild_id != gid && g.guild_name.eq_ignore_ascii_case(trimmed))
        {
            return (DtoValue::from("used"), Vec::new());
        }
        let cost = if self
            .guilds
            .get(&gid)
            .is_some_and(|g| g.clan_uname_change_num > 0)
        {
            100_000_000i64
        } else {
            0i64
        };
        if caller.copper < cost {
            return (DtoValue::from("exceed"), Vec::new());
        }
        caller.copper -= cost;
        if let Some(guild) = self.guilds.get_mut(&gid) {
            guild.guild_name = trimmed.to_owned();
            guild.clan_uname_change_num += 1;
            guild.state_seq = guild.state_seq.saturating_add(1);
        }
        caller.cross_guild_name = trimmed.to_owned();
        let pushes = if cost > 0 {
            vec![PlayerState::build_user_update_push(
                [("copper", DtoValue::from(caller.copper))],
                now_ts,
            )]
        } else {
            Vec::new()
        };
        (DtoValue::from("ok"), pushes)
    }

    pub fn contribute(
        &mut self,
        player: &mut PlayerState,
        build_type: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let Some(&gid) = self.player_guild.get(&player.uid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        let day = Self::day_bucket(now_ts);
        if guild.contri_day_bucket != day {
            guild.contri_day_bucket = day;
            guild.contri_num = 0;
        }
        let Some(member) = guild.members.get_mut(&player.uid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        if member.contri_day_bucket == day && member.contri_type > 0 {
            return Ok((DtoValue::from("processed"), Vec::new()));
        }
        let gain_contri = u64::from(build_type.clamp(1, 3)) * 200;
        let gain_exp = u64::from(build_type.clamp(1, 3)) * 500;
        member.contri_day_bucket = day;
        member.contri_type = build_type.clamp(1, 3);
        member.contri_total = member.contri_total.saturating_add(gain_contri);
        guild.contri_num += 1;
        guild.curr_exp = guild.curr_exp.saturating_add(gain_exp);
        guild.state_seq = guild.state_seq.saturating_add(1);
        player.cross_guild_coin = player.cross_guild_coin.saturating_add(gain_contri);
        let pushes = vec![PushPacket::new(
            "user.updateUser",
            DtoValue::map([(
                "cross_guild_coin",
                DtoValue::from(player.cross_guild_coin),
            )]),
            now_ts,
        )];
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn get_reward(
        &mut self,
        player: &mut PlayerState,
        box_type: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let Some(&gid) = self.player_guild.get(&player.uid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        let Some(guild) = self.guilds.get_mut(&gid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        let box_clamped = box_type.clamp(1, 4);
        let Some(member) = guild.members.get(&player.uid) else {
            return Ok((DtoValue::from("not_In_Guild"), Vec::new()));
        };
        if member.va_reward_type.contains(&box_clamped) {
            return Ok((DtoValue::from("processed"), Vec::new()));
        }
        let pushes = grant_rewards_to_player(
            player,
            &[
                RewardEntry::Copper(20_000),
                RewardEntry::Item { tid: 19_178, qty: 5 },
            ],
            now_ts,
        )?;
        let member = guild.members.get_mut(&player.uid).expect("checked above");
        member.va_reward_type.insert(box_clamped);
        guild.state_seq = guild.state_seq.saturating_add(1);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn get_name_activity_info(&self, uid: u64, now_ts: u64) -> DtoValue {
        let create_time = self
            .get_guild_for_player(uid)
            .map_or(now_ts, |g| g.create_time);
        DtoValue::map([
            ("selfReward", DtoValue::Array(Vec::new())),
            ("sameNum", DtoValue::from(0u32)),
            ("sameList", DtoValue::Array(Vec::new())),
            ("createTime", DtoValue::from(create_time)),
        ])
    }

    pub fn get_tech_info(&self, uid: u64) -> DtoValue {
        let mut out = BTreeMap::new();
        if let Some(gid) = self.player_guild.get(&uid) {
            if let Some(techs) = self.tech_levels.get(gid) {
                for (&tid, &lv) in techs {
                    out.insert(
                        tid.to_string(),
                        DtoValue::map([("level", DtoValue::from(lv))]),
                    );
                }
            }
        }
        DtoValue::Map(out)
    }

    pub fn tech_level_up(&mut self, uid: u64, tech_id: u32) -> DtoValue {
        let Some(&gid) = self.player_guild.get(&uid) else {
            return DtoValue::from("not_In_Guild");
        };
        let entry = self
            .tech_levels
            .entry(gid)
            .or_default()
            .entry(tech_id.max(1))
            .or_insert(0);
        *entry += 1;
        let new_lv = *entry;
        if let Some(guild) = self.guilds.get_mut(&gid) {
            guild.state_seq = guild.state_seq.saturating_add(1);
        }
        DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("level", DtoValue::from(new_lv)),
        ])
    }

    fn member_to_dto(m: &CrossGuildMemberRecord) -> DtoValue {
        let va_arr: Vec<DtoValue> = m
            .va_reward_type
            .iter()
            .copied()
            .map(DtoValue::from)
            .collect();
        DtoValue::map([
            ("uid", DtoValue::from(m.uid)),
            ("pid", DtoValue::from(m.pid.as_str())),
            ("server_id", DtoValue::from(m.server_id)),
            ("uname", DtoValue::from(m.uname.as_str())),
            ("level", DtoValue::from(m.level)),
            ("fight_force", DtoValue::from(m.fight_force)),
            ("utid", DtoValue::from(m.utid)),
            ("quality", DtoValue::from(m.quality)),
            ("dress_id", DtoValue::from(m.dress_id)),
            ("avatar_id", DtoValue::from(m.avatar_id)),
            ("member_type", DtoValue::from(m.member_type)),
            ("join_time", DtoValue::from(m.join_time)),
            ("contri_total", DtoValue::from(m.contri_total)),
            ("contri_type", DtoValue::from(m.contri_type)),
            ("contri_day_bucket", DtoValue::from(m.contri_day_bucket)),
            ("sign_num", DtoValue::from(m.sign_num)),
            ("last_sign_day", DtoValue::from(m.last_sign_day)),
            ("va_reward_type", DtoValue::Array(va_arr)),
        ])
    }

    fn member_from_dto(uid_fallback: u64, create_time_fallback: u64, sm: &BTreeMap<String, DtoValue>) -> CrossGuildMemberRecord {
        let va_reward_type: BTreeSet<u32> = sm
            .get("va_reward_type")
            .and_then(DtoValue::as_array)
            .map(|a| a.iter().filter_map(DtoValue::as_u32).collect())
            .unwrap_or_default();
        CrossGuildMemberRecord {
            uid: sm.get("uid").and_then(DtoValue::as_u64).unwrap_or(uid_fallback),
            pid: sm.get("pid").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
            server_id: sm.get("server_id").and_then(DtoValue::as_u32).unwrap_or(2_900_161),
            uname: sm.get("uname").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
            level: sm.get("level").and_then(DtoValue::as_u32).unwrap_or(1),
            fight_force: sm.get("fight_force").and_then(DtoValue::as_u64).unwrap_or(0),
            utid: sm.get("utid").and_then(DtoValue::as_u32).unwrap_or(1),
            quality: sm.get("quality").and_then(DtoValue::as_u32).unwrap_or(2),
            dress_id: sm.get("dress_id").and_then(DtoValue::as_u32).unwrap_or(1),
            avatar_id: sm.get("avatar_id").and_then(DtoValue::as_u32).unwrap_or(0),
            member_type: sm.get("member_type").and_then(DtoValue::as_u32).unwrap_or(3),
            join_time: sm.get("join_time").and_then(DtoValue::as_u64).unwrap_or(create_time_fallback),
            contri_total: sm.get("contri_total").and_then(DtoValue::as_u64).unwrap_or(0),
            contri_type: sm.get("contri_type").and_then(DtoValue::as_u32).unwrap_or(0),
            contri_day_bucket: sm.get("contri_day_bucket").and_then(DtoValue::as_u64).unwrap_or(0),
            sign_num: sm.get("sign_num").and_then(DtoValue::as_u32).unwrap_or(0),
            last_sign_day: sm.get("last_sign_day").and_then(DtoValue::as_u64).unwrap_or(0),
            va_reward_type,
        }
    }

    fn apply_to_dto(a: &CrossGuildApplyEntry) -> DtoValue {
        DtoValue::map([
            ("qid", DtoValue::from(a.qid)),
            ("uid", DtoValue::from(a.uid)),
            ("pid", DtoValue::from(a.pid.as_str())),
            ("server_id", DtoValue::from(a.server_id)),
            ("uname", DtoValue::from(a.uname.as_str())),
            ("level", DtoValue::from(a.level)),
            ("fight_force", DtoValue::from(a.fight_force)),
            ("utid", DtoValue::from(a.utid)),
            ("quality", DtoValue::from(a.quality)),
            ("dress_id", DtoValue::from(a.dress_id)),
            ("avatar_id", DtoValue::from(a.avatar_id)),
            ("apply_time", DtoValue::from(a.apply_time)),
        ])
    }

    fn apply_from_dto(val: &DtoValue) -> Option<CrossGuildApplyEntry> {
        let m = val.as_map()?;
        let qid = m.get("qid").and_then(DtoValue::as_u64).filter(|&q| q > 0)?;
        let uid = m.get("uid").and_then(DtoValue::as_u64).filter(|&u| u > 0)?;
        Some(CrossGuildApplyEntry {
            qid,
            uid,
            pid: m.get("pid").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
            server_id: m.get("server_id").and_then(DtoValue::as_u32).unwrap_or(2_900_161),
            uname: m.get("uname").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
            level: m.get("level").and_then(DtoValue::as_u32).unwrap_or(1),
            fight_force: m.get("fight_force").and_then(DtoValue::as_u64).unwrap_or(0),
            utid: m.get("utid").and_then(DtoValue::as_u32).unwrap_or(1),
            quality: m.get("quality").and_then(DtoValue::as_u32).unwrap_or(2),
            dress_id: m.get("dress_id").and_then(DtoValue::as_u32).unwrap_or(1),
            avatar_id: m.get("avatar_id").and_then(DtoValue::as_u32).unwrap_or(0),
            apply_time: m.get("apply_time").and_then(DtoValue::as_u64).unwrap_or(0),
        })
    }

    fn dynamic_to_dto(d: &CrossGuildDynamicEntry) -> DtoValue {
        let mut m = BTreeMap::new();
        m.insert("time".to_owned(), DtoValue::from(d.time));
        m.insert("trend_type".to_owned(), DtoValue::from(d.trend_type));
        m.insert("uname".to_owned(), DtoValue::from(d.uname.as_str()));
        if let Some(nt) = d.new_member_type {
            m.insert("new_member_type".to_owned(), DtoValue::from(nt));
        }
        DtoValue::Map(m)
    }

    fn dynamic_from_dto(val: &DtoValue) -> Option<CrossGuildDynamicEntry> {
        let m = val.as_map()?;
        Some(CrossGuildDynamicEntry {
            time: m.get("time").and_then(DtoValue::as_u64).unwrap_or(0),
            trend_type: m.get("trend_type").and_then(DtoValue::as_u32).unwrap_or(101),
            uname: m.get("uname").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
            new_member_type: m.get("new_member_type").and_then(DtoValue::as_u32),
        })
    }

    fn guild_metadata_to_map(guild: &CrossGuildRecord) -> BTreeMap<String, DtoValue> {
        let mut guild_map = BTreeMap::new();
        guild_map.insert("guild_id".to_owned(), DtoValue::from(guild.guild_id));
        guild_map.insert("guild_name".to_owned(), DtoValue::from(guild.guild_name.as_str()));
        guild_map.insert("guild_level".to_owned(), DtoValue::from(guild.guild_level));
        guild_map.insert("curr_exp".to_owned(), DtoValue::from(guild.curr_exp));
        guild_map.insert("guild_icon".to_owned(), DtoValue::from(guild.guild_icon));
        guild_map.insert("post".to_owned(), DtoValue::from(guild.post.as_str()));
        guild_map.insert("slogan".to_owned(), DtoValue::from(guild.slogan.as_str()));
        guild_map.insert("qq".to_owned(), DtoValue::from(guild.qq.as_str()));
        guild_map.insert("password".to_owned(), DtoValue::from(guild.password.as_str()));
        guild_map.insert("create_time".to_owned(), DtoValue::from(guild.create_time));
        guild_map.insert("create_serverid".to_owned(), DtoValue::from(guild.create_serverid));
        guild_map.insert("create_pid".to_owned(), DtoValue::from(guild.create_pid.as_str()));
        guild_map.insert("leader_uid".to_owned(), DtoValue::from(guild.leader_uid));
        guild_map.insert("leader_pid".to_owned(), DtoValue::from(guild.leader_pid.as_str()));
        guild_map.insert("leader_serverid".to_owned(), DtoValue::from(guild.leader_serverid));
        guild_map.insert("leader_name".to_owned(), DtoValue::from(guild.leader_name.as_str()));
        guild_map.insert("leader_utid".to_owned(), DtoValue::from(guild.leader_utid));
        guild_map.insert("leader_level".to_owned(), DtoValue::from(guild.leader_level));
        guild_map.insert("clan_uname_change_num".to_owned(), DtoValue::from(guild.clan_uname_change_num));
        guild_map.insert("contri_num".to_owned(), DtoValue::from(guild.contri_num));
        guild_map.insert("contri_day_bucket".to_owned(), DtoValue::from(guild.contri_day_bucket));
        guild_map.insert("is_npc".to_owned(), DtoValue::from(guild.is_npc));
        guild_map.insert("next_apply_qid".to_owned(), DtoValue::from(guild.next_apply_qid));
        guild_map.insert("state_seq".to_owned(), DtoValue::from(guild.state_seq));
        guild_map.insert(
            "impeach_uids".to_owned(),
            DtoValue::Array(guild.impeach_uids.iter().copied().map(DtoValue::from).collect()),
        );
        guild_map.insert(
            "applies".to_owned(),
            DtoValue::Array(guild.applies.values().map(Self::apply_to_dto).collect()),
        );
        guild_map.insert(
            "dynamics".to_owned(),
            DtoValue::Array(guild.dynamics.iter().map(Self::dynamic_to_dto).collect()),
        );
        guild_map
    }

    pub fn export_world_state(&self) -> DtoValue {
        let mut guilds_arr = Vec::with_capacity(self.guilds.len());
        for guild in self.guilds.values() {
            let mut gm = Self::guild_metadata_to_map(guild);
            gm.insert(
                "members".to_owned(),
                DtoValue::Array(guild.members.values().map(Self::member_to_dto).collect()),
            );
            guilds_arr.push(DtoValue::Map(gm));
        }

        let mut cd_map = BTreeMap::new();
        for (&uid, &ts) in &self.rejoin_cd {
            if ts > 0 {
                cd_map.insert(uid.to_string(), DtoValue::from(ts));
            }
        }

        let mut applied_map = BTreeMap::new();
        for (&uid, gids) in &self.applied_guilds {
            let filtered: Vec<DtoValue> = gids
                .iter()
                .copied()
                .filter(|gid| self.guilds.contains_key(gid))
                .map(DtoValue::from)
                .collect();
            if !filtered.is_empty() {
                applied_map.insert(uid.to_string(), DtoValue::Array(filtered));
            }
        }

        let mut tech_map = BTreeMap::new();
        for (&gid, techs) in &self.tech_levels {
            if self.guilds.contains_key(&gid) && !techs.is_empty() {
                let mut tm = BTreeMap::new();
                for (&tid, &lv) in techs {
                    tm.insert(tid.to_string(), DtoValue::from(lv));
                }
                tech_map.insert(gid.to_string(), DtoValue::Map(tm));
            }
        }

        DtoValue::map([
            ("schema_version", DtoValue::from(1u32)),
            ("next_guild_id", DtoValue::from(self.next_guild_id)),
            ("guilds", DtoValue::Array(guilds_arr)),
            ("rejoin_cd", DtoValue::Map(cd_map)),
            ("applied_guilds", DtoValue::Map(applied_map)),
            ("tech_levels", DtoValue::Map(tech_map)),
        ])
    }

    pub fn import_world_state(&mut self, data: &DtoValue) {
        let Some(map) = data.as_map() else {
            return;
        };
        self.guilds.clear();
        self.player_guild.clear();
        self.rejoin_cd.clear();
        self.applied_guilds.clear();
        self.tech_levels.clear();
        self.next_guild_id = map
            .get("next_guild_id")
            .and_then(DtoValue::as_u64)
            .unwrap_or(10_002)
            .max(10_002);

        if let Some(guilds_arr) = map.get("guilds").and_then(DtoValue::as_array) {
            for gval in guilds_arr {
                let Some(gm) = gval.as_map() else {
                    continue;
                };
                let Some(gid) = gm.get("guild_id").and_then(DtoValue::as_u64).filter(|&g| g > 0) else {
                    continue;
                };
                let create_time = gm.get("create_time").and_then(DtoValue::as_u64).unwrap_or(1_700_000_000);
                let mut members = BTreeMap::new();
                if let Some(m_arr) = gm.get("members").and_then(DtoValue::as_array) {
                    for mval in m_arr {
                        if let Some(mm) = mval.as_map() {
                            let uid = mm.get("uid").and_then(DtoValue::as_u64).unwrap_or(0);
                            if uid > 0 {
                                let rec = Self::member_from_dto(uid, create_time, mm);
                                self.player_guild.insert(uid, gid);
                                members.insert(uid, rec);
                            }
                        }
                    }
                }
                let mut applies = BTreeMap::new();
                let mut max_qid = 0u64;
                if let Some(a_arr) = gm.get("applies").and_then(DtoValue::as_array) {
                    for aval in a_arr {
                        if let Some(app) = Self::apply_from_dto(aval) {
                            max_qid = max_qid.max(app.qid);
                            applies.insert(app.qid, app);
                        }
                    }
                }
                let dynamics = gm
                    .get("dynamics")
                    .and_then(DtoValue::as_array)
                    .map(|arr| arr.iter().filter_map(Self::dynamic_from_dto).collect())
                    .unwrap_or_default();
                let impeach_uids = gm
                    .get("impeach_uids")
                    .and_then(DtoValue::as_array)
                    .map(|arr| arr.iter().filter_map(DtoValue::as_u64).collect())
                    .unwrap_or_default();

                let rec = CrossGuildRecord {
                    guild_id: gid,
                    guild_name: gm.get("guild_name").and_then(DtoValue::as_str).unwrap_or("CrossGuild").to_owned(),
                    guild_level: gm.get("guild_level").and_then(DtoValue::as_u32).unwrap_or(1).max(1),
                    curr_exp: gm.get("curr_exp").and_then(DtoValue::as_u64).unwrap_or(0),
                    guild_icon: gm.get("guild_icon").and_then(DtoValue::as_u32).unwrap_or(1).max(1),
                    post: gm.get("post").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
                    slogan: gm.get("slogan").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
                    qq: gm.get("qq").and_then(DtoValue::as_str).unwrap_or("0").to_owned(),
                    password: gm.get("password").and_then(DtoValue::as_str).unwrap_or("000000").to_owned(),
                    create_time,
                    create_serverid: gm.get("create_serverid").and_then(DtoValue::as_u32).unwrap_or(2_900_161),
                    create_pid: gm.get("create_pid").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
                    leader_uid: gm.get("leader_uid").and_then(DtoValue::as_u64).unwrap_or(0),
                    leader_pid: gm.get("leader_pid").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
                    leader_serverid: gm.get("leader_serverid").and_then(DtoValue::as_u32).unwrap_or(2_900_161),
                    leader_name: gm.get("leader_name").and_then(DtoValue::as_str).unwrap_or("").to_owned(),
                    leader_utid: gm.get("leader_utid").and_then(DtoValue::as_u32).unwrap_or(1),
                    leader_level: gm.get("leader_level").and_then(DtoValue::as_u32).unwrap_or(1),
                    contri_num: gm.get("contri_num").and_then(DtoValue::as_u32).unwrap_or(0),
                    contri_day_bucket: gm.get("contri_day_bucket").and_then(DtoValue::as_u64).unwrap_or(0),
                    impeach_uids,
                    clan_uname_change_num: gm.get("clan_uname_change_num").and_then(DtoValue::as_u32).unwrap_or(0),
                    is_npc: gm.get("is_npc").and_then(DtoValue::as_bool).unwrap_or(gid == Self::SEEDED_NPC_GUILD_ID),
                    members,
                    applies,
                    dynamics,
                    next_apply_qid: gm
                        .get("next_apply_qid")
                        .and_then(DtoValue::as_u64)
                        .unwrap_or(max_qid + 1)
                        .max(max_qid + 1),
                    state_seq: gm.get("state_seq").and_then(DtoValue::as_u64).unwrap_or(1).max(1),
                };
                self.guilds.insert(gid, rec);
                if gid >= self.next_guild_id {
                    self.next_guild_id = gid + 1;
                }
            }
        }
        self.seed_default_npc_guild();

        if let Some(cd_map) = map.get("rejoin_cd").and_then(DtoValue::as_map) {
            for (uid_str, ts_val) in cd_map {
                if let (Ok(u), Some(ts)) = (uid_str.parse::<u64>(), ts_val.as_u64()) {
                    if ts > 0 {
                        self.rejoin_cd.insert(u, ts);
                    }
                }
            }
        }

        // Rebuild applied_guilds 1:1 with surviving guilds and their applies
        if let Some(app_map) = map.get("applied_guilds").and_then(DtoValue::as_map) {
            for (uid_str, arr_val) in app_map {
                if let (Ok(u), Some(arr)) = (uid_str.parse::<u64>(), arr_val.as_array()) {
                    if self.player_guild.contains_key(&u) {
                        continue;
                    }
                    let set: BTreeSet<u64> = arr
                        .iter()
                        .filter_map(DtoValue::as_u64)
                        .filter(|gid| {
                            self.guilds
                                .get(gid)
                                .is_some_and(|g| g.applies.values().any(|a| a.uid == u))
                        })
                        .collect();
                    if !set.is_empty() {
                        self.applied_guilds.insert(u, set);
                    }
                }
            }
        }
        for (&gid, guild) in &mut self.guilds {
            let player_guild = &self.player_guild;
            guild.applies.retain(|_, a| !player_guild.contains_key(&a.uid));
            for a in guild.applies.values() {
                self.applied_guilds.entry(a.uid).or_default().insert(gid);
            }
        }

        if let Some(tech_map) = map.get("tech_levels").and_then(DtoValue::as_map) {
            for (gid_str, t_val) in tech_map {
                if let (Ok(gid), Some(tm)) = (gid_str.parse::<u64>(), t_val.as_map()) {
                    if self.guilds.contains_key(&gid) {
                        let mut per_tech = BTreeMap::new();
                        for (tid_str, lv_val) in tm {
                            if let (Ok(tid), Some(lv)) = (tid_str.parse::<u32>(), lv_val.as_u32()) {
                                per_tech.insert(tid, lv);
                            }
                        }
                        if !per_tech.is_empty() {
                            self.tech_levels.insert(gid, per_tech);
                        }
                    }
                }
            }
        }
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let gid = self.player_guild.get(&uid).copied().unwrap_or(0);
        let cd = self.rejoin_cd.get(&uid).copied().unwrap_or(0);
        let applied: Vec<DtoValue> = self
            .applied_guilds
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        if gid == 0 && cd == 0 && applied.is_empty() {
            return None;
        }
        let mut out = BTreeMap::new();
        out.insert("guild_id".to_owned(), DtoValue::from(gid));
        out.insert("rejoin_cd".to_owned(), DtoValue::from(cd));
        out.insert("applied_guilds".to_owned(), DtoValue::Array(applied));
        if let Some(guild) = (gid > 0).then(|| self.guilds.get(&gid)).flatten() {
            let mut guild_map = Self::guild_metadata_to_map(guild);
            if let Some(techs) = self.tech_levels.get(&gid) {
                let mut tm = BTreeMap::new();
                for (&tid, &lv) in techs {
                    tm.insert(tid.to_string(), DtoValue::from(lv));
                }
                guild_map.insert("tech_levels".to_owned(), DtoValue::Map(tm));
            }
            if let Some(m) = guild.members.get(&uid) {
                guild_map.insert("self_member".to_owned(), Self::member_to_dto(m));
            }
            out.insert("guild".to_owned(), DtoValue::Map(guild_map));
        }
        Some(DtoValue::Map(out))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(map) = data.as_map() else {
            return;
        };
        let cd = map.get("rejoin_cd").and_then(DtoValue::as_u64).unwrap_or(0);
        if cd > 0 {
            self.rejoin_cd.insert(uid, cd);
        }
        if let Some(arr) = map.get("applied_guilds").and_then(DtoValue::as_array) {
            let set: BTreeSet<u64> = arr.iter().filter_map(DtoValue::as_u64).collect();
            if !set.is_empty() {
                self.applied_guilds.insert(uid, set);
            }
        }
        let gid = map.get("guild_id").and_then(DtoValue::as_u64).unwrap_or(0);
        if gid == 0 {
            return;
        }
        if let Some(gm) = map.get("guild").and_then(DtoValue::as_map) {
            let guild_name = gm
                .get("guild_name")
                .and_then(DtoValue::as_str)
                .unwrap_or("CrossGuild")
                .to_owned();
            let guild_level = gm
                .get("guild_level")
                .and_then(DtoValue::as_u32)
                .unwrap_or(1)
                .max(1);
            let curr_exp = gm.get("curr_exp").and_then(DtoValue::as_u64).unwrap_or(0);
            let guild_icon = gm
                .get("guild_icon")
                .and_then(DtoValue::as_u32)
                .unwrap_or(1)
                .max(1);
            let post = gm
                .get("post")
                .and_then(DtoValue::as_str)
                .unwrap_or("")
                .to_owned();
            let slogan = gm
                .get("slogan")
                .and_then(DtoValue::as_str)
                .unwrap_or("")
                .to_owned();
            let qq = gm
                .get("qq")
                .and_then(DtoValue::as_str)
                .unwrap_or("0")
                .to_owned();
            let password = gm
                .get("password")
                .and_then(DtoValue::as_str)
                .unwrap_or("000000")
                .to_owned();
            let create_time = gm
                .get("create_time")
                .and_then(DtoValue::as_u64)
                .unwrap_or(1_700_000_000);
            let create_serverid = gm
                .get("create_serverid")
                .and_then(DtoValue::as_u32)
                .unwrap_or(2_900_161);
            let create_pid = gm
                .get("create_pid")
                .and_then(DtoValue::as_str)
                .unwrap_or("")
                .to_owned();
            let leader_uid = gm
                .get("leader_uid")
                .and_then(DtoValue::as_u64)
                .unwrap_or(uid);
            let leader_pid = gm
                .get("leader_pid")
                .and_then(DtoValue::as_str)
                .unwrap_or("")
                .to_owned();
            let leader_serverid = gm
                .get("leader_serverid")
                .and_then(DtoValue::as_u32)
                .unwrap_or(2_900_161);
            let leader_name = gm
                .get("leader_name")
                .and_then(DtoValue::as_str)
                .unwrap_or("")
                .to_owned();
            let leader_utid = gm
                .get("leader_utid")
                .and_then(DtoValue::as_u32)
                .unwrap_or(1);
            let leader_level = gm
                .get("leader_level")
                .and_then(DtoValue::as_u32)
                .unwrap_or(1);
            let clan_uname_change_num = gm
                .get("clan_uname_change_num")
                .and_then(DtoValue::as_u32)
                .unwrap_or(0);
            let contri_num = gm
                .get("contri_num")
                .and_then(DtoValue::as_u32)
                .unwrap_or(0);
            let contri_day_bucket = gm
                .get("contri_day_bucket")
                .and_then(DtoValue::as_u64)
                .unwrap_or(0);
            let incoming_seq = gm
                .get("state_seq")
                .and_then(DtoValue::as_u64)
                .unwrap_or(0);

            let is_new = !self.guilds.contains_key(&gid);
            let entry = self.guilds.entry(gid).or_insert_with(|| CrossGuildRecord {
                guild_id: gid,
                guild_name: guild_name.clone(),
                guild_level,
                curr_exp,
                guild_icon,
                post: post.clone(),
                slogan: slogan.clone(),
                qq: qq.clone(),
                password: password.clone(),
                create_time,
                create_serverid,
                create_pid: create_pid.clone(),
                leader_uid,
                leader_pid: leader_pid.clone(),
                leader_serverid,
                leader_name: leader_name.clone(),
                leader_utid,
                leader_level,
                contri_num,
                contri_day_bucket,
                impeach_uids: BTreeSet::new(),
                clan_uname_change_num,
                is_npc: gid == Self::SEEDED_NPC_GUILD_ID,
                members: BTreeMap::new(),
                applies: BTreeMap::new(),
                dynamics: Vec::new(),
                next_apply_qid: 1,
                state_seq: incoming_seq.max(1),
            });

            if is_new || incoming_seq >= entry.state_seq {
                entry.guild_name = guild_name;
                entry.guild_level = guild_level;
                entry.curr_exp = curr_exp;
                entry.guild_icon = guild_icon;
                entry.post = post;
                entry.slogan = slogan;
                entry.qq = qq;
                entry.password = password;
                entry.leader_uid = leader_uid;
                entry.leader_pid = leader_pid;
                entry.leader_serverid = leader_serverid;
                entry.leader_name = leader_name;
                entry.leader_utid = leader_utid;
                entry.leader_level = leader_level;
                entry.clan_uname_change_num = clan_uname_change_num;
                entry.contri_num = contri_num;
                entry.contri_day_bucket = contri_day_bucket;
                entry.state_seq = incoming_seq.max(entry.state_seq);

                if let Some(d_arr) = gm.get("dynamics").and_then(DtoValue::as_array) {
                    entry.dynamics = d_arr.iter().filter_map(Self::dynamic_from_dto).collect();
                }
                if let Some(a_arr) = gm.get("applies").and_then(DtoValue::as_array) {
                    let mut applies = BTreeMap::new();
                    let mut max_q = 0u64;
                    for aval in a_arr {
                        if let Some(app) = Self::apply_from_dto(aval) {
                            max_q = max_q.max(app.qid);
                            applies.insert(app.qid, app);
                        }
                    }
                    entry.applies = applies;
                    entry.next_apply_qid = gm
                        .get("next_apply_qid")
                        .and_then(DtoValue::as_u64)
                        .unwrap_or(max_q + 1)
                        .max(max_q + 1);
                }
                if let Some(imp_arr) = gm.get("impeach_uids").and_then(DtoValue::as_array) {
                    entry.impeach_uids = imp_arr.iter().filter_map(DtoValue::as_u64).collect();
                }
                if let Some(tm) = gm.get("tech_levels").and_then(DtoValue::as_map) {
                    let mut per_tech = BTreeMap::new();
                    for (tid_str, lv_val) in tm {
                        if let (Ok(tid), Some(lv)) = (tid_str.parse::<u32>(), lv_val.as_u32()) {
                            per_tech.insert(tid, lv);
                        }
                    }
                    self.tech_levels.insert(gid, per_tech);
                }
            }

            if let Some(sm) = gm.get("self_member").and_then(DtoValue::as_map) {
                let mem = Self::member_from_dto(uid, create_time, sm);
                entry.members.insert(uid, mem);
            }
            self.player_guild.insert(uid, gid);
            if gid >= self.next_guild_id {
                self.next_guild_id = gid + 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::BagCategory;

    #[test]
    fn rem5_cross_guild_sign_and_get_reward_are_atomic_on_bag_full() {
        const TS: u64 = 1_700_000_000;
        let mut cg = CrossGuildEngine::new();
        let mut p = PlayerState::new(901, "GuildAtomicTester", 1);
        p.level = 50;
        p.gold = 10_000;
        p.copper = 1_000_000_000;

        let (create_ret, _) = cg.create_guild(&mut p, "Atomic", TS).unwrap();
        assert_eq!(create_ret.get("ret").and_then(DtoValue::as_str), Some("ok"));
        let gid = cg.player_guild[&p.uid];
        let seq_before = cg.guilds[&gid].state_seq;
        let dyn_len_before = cg.guilds[&gid].dynamics.len();

        // Force Item bag capacity to 0 so `SIGN_REWARD` / `get_reward` fail with `bag_full`
        for cat in BagCategory::ALL {
            p.bag.grid_max.insert(cat, 0);
        }

        assert_eq!(cg.sign(&mut p, TS).unwrap_err(), "bag_full");
        let g = &cg.guilds[&gid];
        let m = &g.members[&p.uid];
        assert_eq!(m.last_sign_day, 0);
        assert_eq!(m.sign_num, 0);
        assert_eq!(g.curr_exp, 0);
        assert_eq!(g.guild_level, 1);
        assert_eq!(g.dynamics.len(), dyn_len_before);
        assert_eq!(g.state_seq, seq_before);
        assert_eq!(p.cross_guild_level, 1);

        assert_eq!(cg.get_reward(&mut p, 1, TS).unwrap_err(), "bag_full");
        let g2 = &cg.guilds[&gid];
        assert!(g2.members[&p.uid].va_reward_type.is_empty());
        assert_eq!(g2.state_seq, seq_before);

        // Restore capacity -> both sign and get_reward now succeed cleanly
        for cat in BagCategory::ALL {
            p.bag.grid_max.insert(cat, 300);
        }
        let (sign_ok, _) = cg.sign(&mut p, TS).expect("sign after freeing bag");
        assert_eq!(sign_ok.as_str(), Some("ok"));
        assert_eq!(cg.guilds[&gid].members[&p.uid].sign_num, 1);
        let (rw_ok, _) = cg.get_reward(&mut p, 1, TS).expect("get_reward after freeing bag");
        assert_eq!(rw_ok.as_str(), Some("ok"));
        assert!(cg.guilds[&gid].members[&p.uid].va_reward_type.contains(&1));
    }
}
