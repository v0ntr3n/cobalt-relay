//! Crash-proof Turn-Based Battle Simulator (`FightProxy.lua`, `FightOperateLogic.lua`, `BaseUnit.lua`, `PropertyKey.lua`),
//! PvE Campaign Copy (`CopyData.lua`, `CopyProxy.lua`, `CopyInfoDataController.lua`, `EliteCopyData.lua`),
//! Daily Copy (`DailyCopyData.lua`, `DailyCopyProxy.lua`), Babel Tower (`BabelTowerData.lua`, `BabelTowerProxy.lua`),
//! Trial Tower & Purgatory (`DotaData.lua`, `DotaProxy.lua`), Awake Copy (`AwakeCopyData.lua`),
//! World Boss / Fiend / Rebel (`WorldBossData.lua`, `FiendData.lua`, `RebelData.lua`, `RebelProxy.lua`),
//! Territory Patrol (`DiscoverData.lua`), Devil Copy (`DevilCopyProxy.lua`), Soaring Copy (`SoaringCopyProxy.lua`),
//! PvP Arena & TimeMachine Arena (`ArenaData.lua`, `ArenaProxy.lua`, `TmArenaData.lua`, `TmArenaProxy.lua`),
//! Sign-In & Super Check-In (`SignInData.lua`, `ActivitySignInProxy.lua`, `SuperCheckInData.lua`),
//! Online Rewards (`ActOnlineData.lua`, `OnlineOpenProxy.lua`), Daily Quests & Tasks (`DayTaskData.lua`, `TaskData.lua`),
//! Achievements (`AchievementData.lua`), and Stamina Supply Banquet (`ActChickenData.lua`, `ActivityChickenProxy.lua`).

use std::collections::{BTreeMap, BTreeSet};

use crate::mail::{grant_rewards_to_player, RewardEntry};
use crate::player::{BagCategory, BagDelta, BagState, HeroInstance, PlayerState};
use crate::protocol::{decode_amf3, encode_amf3, push, DtoValue, PushPacket};

// ============================================================================
// Pure-Rust Safe RFC 1950 Zlib + AMF3 Binary Helpers (Zero External Crates)
// ============================================================================

const MOD_ADLER: u32 = 65_521;
const ADLER_NMAX: usize = 5_552;

/// Computes the RFC 1950 Adler-32 checksum of `data`.
pub fn adler32_checksum(data: &[u8]) -> u32 {
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for chunk in data.chunks(ADLER_NMAX) {
        for &b in chunk {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MOD_ADLER;
        s2 %= MOD_ADLER;
    }
    (s2 << 16) | s1
}

/// Wraps `data` in a valid RFC 1950 Zlib stream (`0x78 0x01` + RFC 1951 Stored blocks + Adler-32)
/// so `GameUtil:unzipData(blob)` in Cocos2d-Lua and `gserver_protocol::zlib_decompress` decode it cleanly.
pub fn zlib_compress_rfc1950(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + (data.len() / 65_535 + 1) * 5 + 6);
    // CMF = 0x78 (deflate, 32K window), FLG = 0x01 ((0x78 * 256 + 0x01) % 31 == 0)
    out.push(0x78);
    out.push(0x01);

    if data.is_empty() {
        // Single final empty stored block: BFINAL=1, BTYPE=00 -> 0x01
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        let chunks: Vec<&[u8]> = data.chunks(65_535).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let is_final = i + 1 == chunks.len();
            out.push(if is_final { 0x01 } else { 0x00 });
            let len = chunk.len() as u16;
            let nlen = !len;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }

    out.extend_from_slice(&adler32_checksum(data).to_be_bytes());
    out
}

/// Decompresses an RFC 1950 Zlib Stored-block stream produced by [`zlib_compress_rfc1950`],
/// verifying the RFC 1950 header and Adler-32 integrity trailer.
pub fn zlib_decompress_rfc1950(input: &[u8]) -> Result<Vec<u8>, &'static str> {
    if input.len() < 6 {
        return Err("zlib_eof");
    }
    let cmf = input[0];
    let flg = input[1];
    if (cmf & 0x0F) != 8 || ((u16::from(cmf) << 8 | u16::from(flg)) % 31) != 0 || (flg & 0x20) != 0 {
        return Err("zlib_bad_header");
    }
    let payload_end = input.len() - 4;
    let mut pos = 2usize;
    let mut out = Vec::new();
    loop {
        if pos >= payload_end {
            return Err("zlib_truncated_block");
        }
        let hdr = input[pos];
        pos += 1;
        let bfinal = (hdr & 0x01) != 0;
        let btype = (hdr >> 1) & 0x03;
        if btype != 0 {
            return Err("zlib_unsupported_block_type");
        }
        if pos + 4 > payload_end {
            return Err("zlib_truncated_stored_len");
        }
        let len = u16::from_le_bytes([input[pos], input[pos + 1]]);
        let nlen = u16::from_le_bytes([input[pos + 2], input[pos + 3]]);
        pos += 4;
        if len != !nlen {
            return Err("zlib_stored_len_mismatch");
        }
        let chunk_len = usize::from(len);
        if pos + chunk_len > payload_end {
            return Err("zlib_truncated_stored_data");
        }
        out.extend_from_slice(&input[pos..pos + chunk_len]);
        pos += chunk_len;
        if bfinal {
            break;
        }
    }
    let expected = u32::from_be_bytes([
        input[payload_end],
        input[payload_end + 1],
        input[payload_end + 2],
        input[payload_end + 3],
    ]);
    if adler32_checksum(&out) != expected {
        return Err("zlib_adler32_mismatch");
    }
    Ok(out)
}

/// Encodes `val` into AMF3 and compresses it into an RFC 1950 Zlib binary blob (`0x78...`)
/// matching `FightProxy:decodeFightReport(blob)` (`amf3.decode(GameUtil:unzipData(blob))`).
pub fn encode_zlib_amf3(val: &DtoValue) -> Vec<u8> {
    zlib_compress_rfc1950(&encode_amf3(val))
}

/// Decompresses an RFC 1950 Zlib binary blob and decodes the inner AMF3 value.
pub fn decode_zlib_amf3(blob: &[u8]) -> Result<DtoValue, &'static str> {
    let raw = zlib_decompress_rfc1950(blob)?;
    decode_amf3(&raw).map_err(|_| "amf3_decode_failed")
}

// ============================================================================
// Section 1: Battle Engine (`serverData` & `fightReport`)
// ============================================================================

/// Authentic monster `htid`s (`>= 100_001` in `monster.db` table `monster`),
/// guaranteeing `UnitFactory:creatUnit` routes to `MonsterReader:getRowById` and resolves real rows!
pub const VALID_MONSTER_HTIDS: &[u32] = &[
    1_010_111, // Chapter 1 Stronghold 101
    1_010_113,
    1_010_115,
    1_010_117,
    1_010_119,
    1_020_111, // Chapter 1 Stronghold 102
    1_020_113,
    1_020_115,
    1_030_111, // Chapter 1 Stronghold 103
    1_030_113,
    1_040_111, // Chapter 1 Stronghold 104
    1_040_113,
    1_050_111, // Chapter 1 Stronghold 105
    1_050_113,
    100_001,   // Opening battle monsters
    100_002,
    100_003,
    100_004,
    500_101,   // Special / Boss monsters
    600_101,
];

fn is_valid_hero_template_id(htid: u32) -> bool {
    htid > 0
        && htid <= 20_000
        && (gserver_data::hero_skill_entry_by_htid(htid).is_some()
            || gserver_data::find_inherited_tier_skill_entry(htid).is_some())
}

static STAGE_MONSTERS_TABLE: std::sync::OnceLock<std::collections::HashMap<u32, Vec<(u32, u32)>>> =
    std::sync::OnceLock::new();

fn stage_monsters_table() -> &'static std::collections::HashMap<u32, Vec<(u32, u32)>> {
    STAGE_MONSTERS_TABLE.get_or_init(|| {
        let mut map = std::collections::HashMap::with_capacity(4800);
        for line in include_str!("data/stage_monsters.tsv").lines() {
            let Some((sid_str, units_str)) = line.split_once('\t') else {
                continue;
            };
            let Ok(sid) = sid_str.trim().parse::<u32>() else {
                continue;
            };
            let mut units = Vec::new();
            for pair in units_str.split(',') {
                if let Some((h_str, p_str)) = pair.split_once(':') {
                    if let (Ok(h), Ok(p)) = (h_str.parse::<u32>(), p_str.parse::<u32>()) {
                        units.push((h, p));
                    }
                }
            }
            if !units.is_empty() {
                map.insert(sid, units);
            }
        }
        map
    })
}

/// Resolves authentic monster `htid` pairs (`>= 100_001` in `monster.db` table `monster`) for a campaign stronghold.
pub fn stage_monster_htids(copy_id: u32) -> (u32, u32) {
    if let Some(entries) = stage_monsters_table().get(&copy_id) {
        if entries.len() >= 2 {
            return (entries[0].0, entries[1].0);
        } else if let Some(&(first, _)) = entries.first() {
            return (first, first);
        }
    }
    match copy_id {
        100_001 => (100_001, 100_002),
        100_101 => (1_010_111, 1_010_113),
        100_102 => (1_020_111, 1_020_113),
        100_103 => (1_030_111, 1_030_113),
        100_105 => (1_050_111, 1_050_113),
        100_106 => (1_040_111, 1_040_113),
        _ => {
            let idx1 = (copy_id as usize) % VALID_MONSTER_HTIDS.len();
            let idx2 = (idx1 + 1) % VALID_MONSTER_HTIDS.len();
            (VALID_MONSTER_HTIDS[idx1], VALID_MONSTER_HTIDS[idx2])
        }
    }
}

/// Builds the authentic enemy squad (`team2`) for any campaign / elite / daily / TM stage
/// from the official `copy.db` + `copy_small.db` + `timeMachine_copy.db` + `team.db` tables.
pub fn build_stage_team2(copy_id: u32, hid_base: u64, monster_lv: u32) -> Vec<CombatUnit> {
    if let Some(entries) = stage_monsters_table().get(&copy_id) {
        return entries
            .iter()
            .enumerate()
            .map(|(idx, &(htid, pos))| {
                CombatUnit::monster(hid_base + idx as u64, htid, pos, monster_lv)
            })
            .collect();
    }
    let (m1, m2) = stage_monster_htids(copy_id);
    vec![
        CombatUnit::monster(hid_base, m1, 0, monster_lv),
        CombatUnit::monster(hid_base + 1, m2, 1, monster_lv),
    ]
}

/// Combat unit snapshot used by the deterministic simulator and `battleInfo.arrTeam*` DTO builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CombatUnit {
    pub hid: u64,
    pub htid: u32,
    /// Zero-based formation slot `0..=5` (`FightOperateLogic.lua`: `postionIndex = position + 1`).
    pub position: u32,
    pub level: u32,
    pub country: u32,
    pub dress_id: u32,
    pub star_lv: u32,
    pub evolve_level: u32,
    pub awake_rank: u32,
    pub awake_level: u32,
    pub max_hp: i64,
    pub cur_hp: i64,
    pub atk: i64,
    pub pdef: i64,
    pub mdef: i64,
    pub speed: i64,
    /// Standard `vnsg2` `BaseUnit` / `PropertyKey["27".."28"]` rage scale (`50` init, `100` max/cost).
    pub cur_rage: i32,
    pub max_rage: i32,
    pub rage_cost: i32,
    pub normal_skill_id: u32,
    pub rage_skill_id: u32,
    pub damage_dealt: i64,
    pub damage_taken: i64,
    pub kills: u32,
}

impl CombatUnit {
    pub fn from_hero(hero: &HeroInstance, position: u32) -> Self {
        let safe_htid = if is_valid_hero_template_id(hero.htid) || hero.htid > 20_000 {
            hero.htid
        } else {
            1 // Nam Chủ Tướng fallback if caller constructed an unmapped <=20000 htid
        };
        let canonical =
            gserver_data::resolve_hero_battle_skills_with_awake(safe_htid, hero.awake_rank);
        let has_stale_fallback = hero.normal_skill_id == gserver_data::FALLBACK_NORMAL_SKILL_ID
            && hero.rage_skill_id == gserver_data::FALLBACK_RAGE_SKILL_ID
            && !canonical.used_any_fallback();
        let normal_skill_id = if !has_stale_fallback
            && hero.normal_skill_id > 0
            && gserver_data::is_validated_skill_id(hero.normal_skill_id)
        {
            hero.normal_skill_id
        } else {
            canonical.normal_skill_id
        };
        let rage_skill_id = if !has_stale_fallback
            && hero.rage_skill_id > 0
            && gserver_data::is_validated_skill_id(hero.rage_skill_id)
        {
            hero.rage_skill_id
        } else {
            canonical.rage_skill_id
        };
        Self {
            hid: hero.hid,
            htid: safe_htid,
            position: position.min(5),
            level: hero.level.max(1),
            country: hero.country.clamp(1, 4),
            dress_id: 0, // Must be 0 unless validated against fashion.db
            star_lv: hero.quality.max(1),
            evolve_level: hero.evolve_level,
            awake_rank: hero.awake_rank,
            awake_level: hero.awake_level,
            max_hp: hero.max_hp.max(1),
            cur_hp: hero.cur_hp.clamp(1, hero.max_hp.max(1)),
            atk: hero.atk.max(10),
            pdef: hero.pdef.max(0),
            mdef: hero.mdef.max(0),
            speed: hero.speed.max(1),
            cur_rage: 50,
            max_rage: 100,
            rage_cost: 100,
            normal_skill_id,
            rage_skill_id,
            damage_dealt: 0,
            damage_taken: 0,
            kills: 0,
        }
    }

    pub fn monster(hid: u64, htid: u32, position: u32, level: u32) -> Self {
        // Preserve valid hero templates (e.g. Arena NPC guards 310 / PvP protagonist 2),
        // preserve valid monster.db IDs (>= 100_001), and remap any invalid < 100_001 non-hero ID
        // (such as legacy 5001..5010 or strongh icon_ids 20_001..20_024) to a verified monster.db ID!
        let safe_htid = if is_valid_hero_template_id(htid) || htid >= 100_001 {
            htid
        } else {
            VALID_MONSTER_HTIDS[(htid as usize) % VALID_MONSTER_HTIDS.len()]
        };
        let lv = i64::from(level.max(1));
        let max_hp = 800 + lv * 260;
        let (normal_skill_id, rage_skill_id) =
            gserver_data::resolve_unit_or_monster_battle_skills(safe_htid);
        let country = gserver_data::hero_skill_entry_by_htid(safe_htid)
            .filter(|e| e.country > 0)
            .map(|e| u32::from(e.country))
            .unwrap_or(4);
        Self {
            hid,
            htid: safe_htid,
            position: position.min(5),
            level: level.max(1),
            country,
            dress_id: 0,
            star_lv: 3,
            evolve_level: 0,
            awake_rank: 0,
            awake_level: 0,
            max_hp,
            cur_hp: max_hp,
            atk: 140 + lv * 40,
            pdef: 60 + lv * 18,
            mdef: 60 + lv * 18,
            speed: 85 + lv,
            cur_rage: 50,
            max_rage: 100,
            rage_cost: 100,
            normal_skill_id,
            rage_skill_id,
            damage_dealt: 0,
            damage_taken: 0,
            kills: 0,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.cur_hp > 0
    }

    /// Serializes a unit into the exact `BaseUnit:init(data)` + `PropertyKey.lua` schema
    /// (`vnsg2_playable_modes_audit.md` Section 1.3) so `UnitFactory:createUnit` never hits nil fields.
    pub fn to_unit_dto(&self) -> DtoValue {
        DtoValue::map([
            ("hid", DtoValue::from(self.hid)),
            ("htid", DtoValue::from(self.htid)),
            ("position", DtoValue::from(self.position.min(5))),
            ("level", DtoValue::from(self.level.max(1))),
            ("maxHp", DtoValue::from(self.max_hp.max(1))),
            ("curHp", DtoValue::from(self.cur_hp.max(0))),
            ("currHp", DtoValue::from(self.cur_hp.max(0))),
            ("country", DtoValue::from(self.country.clamp(1, 4))),
            ("maxRage", DtoValue::from(self.max_rage)),
            ("curRage", DtoValue::from(self.cur_rage)),
            ("rage", DtoValue::from(self.cur_rage)),
            ("rage_cost", DtoValue::from(self.rage_cost)),
            ("dress_id", DtoValue::from(self.dress_id)),
            ("dress", DtoValue::from(self.dress_id)),
            ("star_lv", DtoValue::from(self.star_lv)),
            ("evolve_level", DtoValue::from(self.evolve_level)),
            ("awake_rank", DtoValue::from(self.awake_rank)),
            ("awake_level", DtoValue::from(self.awake_level)),
            ("gold_rank", DtoValue::from(0u32)),
            ("gold_level", DtoValue::from(0u32)),
            ("normalSkill", DtoValue::from(self.normal_skill_id)),
            ("rageSkill", DtoValue::from(self.rage_skill_id)),
            (
                "arrSkill",
                DtoValue::array([
                    DtoValue::array([DtoValue::from(self.normal_skill_id), DtoValue::from(1u32)]),
                    DtoValue::array([DtoValue::from(self.rage_skill_id), DtoValue::from(1u32)]),
                ]),
            ),
            ("ImmuneIds", DtoValue::array(Vec::<DtoValue>::new())),
            // PropertyKey.map_config camelCase stat keys (`PropertyKey.lua` / `BaseUnit:init`)
            ("hpBase", DtoValue::from(self.max_hp.max(1))),
            ("meleeAtkBase", DtoValue::from(self.atk)),
            ("magicAtkBase", DtoValue::from(self.atk)),
            ("meleeDefBase", DtoValue::from(self.pdef)),
            ("magicDefBase", DtoValue::from(self.mdef)),
            ("generalAtkBase", DtoValue::from(self.atk)),
            ("speedBase", DtoValue::from(self.speed)),
            ("initRage", DtoValue::from(self.cur_rage)),
            ("rageTop", DtoValue::from(self.max_rage)),
            ("finalDamage", DtoValue::from((self.atk / 10).max(0))),
            ("hit", DtoValue::from(10_000i32)),
            ("crit", DtoValue::from(500i32)),
        ])
    }
}

/// Action log step recorded in `arrReaction` & `rageQueue` battle replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BattleStep {
    pub round: u32,
    pub attack_round: u32,
    pub attacker_hid: u64,
    pub defender_hid: u64,
    pub skill_id: u32,
    /// `1` = normal attack (`com_atk`), `2` = rage attack (`angry_atk`).
    pub skill_index: u32,
    pub is_rage_skill: bool,
    pub damage: i64,
    pub defender_hp_after: i64,
}

/// Complete battle simulation result and `FightProxy` report structure (`BattleRecord`).
#[derive(Debug, Clone)]
pub struct SimulatedBattle {
    pub brid: u64,
    pub is_win: bool,
    /// `FightProxy:isSuccessFight()` checks `appraisal == 50`! (`50` = Win, `10` = Defeat)
    pub appraisal: u32,
    pub stars: u32,
    pub rounds: u32,
    pub steps: Vec<BattleStep>,
    pub server_attack_dto: DtoValue,
    pub fight_report_dto: DtoValue,
}

/// Alias matching `BattleRecord::to_report_dto` in audit documentation.
pub type BattleRecord = SimulatedBattle;

impl SimulatedBattle {
    /// Returns the decoded `fightReport` DTO table (`Section 1.4`).
    pub fn to_report_dto(&self) -> DtoValue {
        self.fight_report_dto.clone()
    }

    /// Encodes `fightReport` as raw AMF3 bytes (used inside `DtoValue::Bytes` when `gserver`
    /// `bridge::dto_to_amf3(..., true)` applies RFC 1950 Zlib compression at the wire boundary).
    pub fn to_amf3_report_bytes(&self) -> Vec<u8> {
        encode_amf3(&self.fight_report_dto)
    }

    /// Encodes `fightReport` directly into an RFC 1950 Zlib-compressed AMF3 binary blob (`0x78...`)
    /// for standalone Type B consumers (`FightProxy:decodeFightReport(blob)`).
    pub fn to_zlib_amf3_report_bytes(&self) -> Vec<u8> {
        encode_zlib_amf3(&self.fight_report_dto)
    }
}

/// Builds the `CopyProxy:groupDrops(data)` drop dictionary (`CopyProxy.lua:995-1008`):
/// `{ copper = <int>, soul = <int>, item = { ["<item_tid>"] = <num>, ... } }`.
pub fn build_copy_drop_dto(drops: &[RewardEntry]) -> DtoValue {
    let mut copper: i64 = 0;
    let mut soul: u64 = 0;
    let mut item_map: BTreeMap<String, DtoValue> = BTreeMap::new();
    for entry in drops {
        match *entry {
            RewardEntry::Copper(c) => copper = copper.saturating_add(c),
            RewardEntry::HeroSoul(s) => soul = soul.saturating_add(s),
            RewardEntry::Item { tid, qty } => {
                let prev = item_map
                    .get(&tid.to_string())
                    .and_then(DtoValue::as_u64)
                    .unwrap_or(0);
                item_map.insert(tid.to_string(), DtoValue::from(prev + u64::from(qty)));
            }
            _ => {}
        }
    }
    DtoValue::map([
        ("copper", DtoValue::from(copper)),
        ("soul", DtoValue::from(soul)),
        ("item", DtoValue::Map(item_map)),
    ])
}

fn ensure_disjoint_team_hids(team1: &[CombatUnit], team2: &[CombatUnit]) -> Vec<CombatUnit> {
    let used: BTreeSet<u64> = team1.iter().map(|u| u.hid).collect();
    let mut fixed = team2.to_vec();
    let mut seen = used;
    for (idx, u) in fixed.iter_mut().enumerate() {
        if u.hid == 0 || seen.contains(&u.hid) {
            let mut candidate = 90_000_001u64 + idx as u64;
            while seen.contains(&candidate) {
                candidate += 1;
            }
            u.hid = candidate;
        }
        seen.insert(u.hid);
    }
    fixed
}

/// Builds stage-specific `battleInfo.extraMonster` entries from `battle_event.monster_change`.
pub fn build_stage_extra_monsters(
    stage_id: u32,
    team1_units: &[CombatUnit],
    monster_lv: u32,
) -> BTreeMap<String, DtoValue> {
    let mut extra = BTreeMap::new();
    for &mid in gserver_data::stage_extra_monsters(stage_id) {
        if mid == 1 {
            if let Some(hero) = team1_units
                .iter()
                .find(|u| gserver_data::is_protagonist_htid(u.htid))
                .or_else(|| team1_units.first())
            {
                extra.insert(hero.hid.to_string(), hero.to_unit_dto());
            }
        } else {
            let unit = CombatUnit::monster(u64::from(mid), mid, 1, monster_lv.max(1));
            extra.insert(mid.to_string(), unit.to_unit_dto());
        }
    }
    extra
}

/// Builds the crash-proof `*.attack` / `serverData` DTO verified from `FightProxy:parseBattleInfo`
/// and `FightOperateLogic:startFight` (`brid`, `arrSeed`, `atkTurn`, `drop`, `battleInfo`,
/// and string-keyed `userInfo = {"1": u1, "2": u2}`).
#[allow(clippy::too_many_arguments)]
pub fn build_attack_server_dto(
    brid: u64,
    is_pvp: bool,
    team1_units: &[CombatUnit],
    team2_units: &[CombatUnit],
    user1_dto: DtoValue,
    user2_dto: DtoValue,
    drops: &[RewardEntry],
) -> DtoValue {
    build_attack_server_dto_with_extra(
        brid,
        is_pvp,
        team1_units,
        team2_units,
        user1_dto,
        user2_dto,
        drops,
        BTreeMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_attack_server_dto_with_extra(
    brid: u64,
    is_pvp: bool,
    team1_units: &[CombatUnit],
    team2_units: &[CombatUnit],
    user1_dto: DtoValue,
    user2_dto: DtoValue,
    drops: &[RewardEntry],
    extra_monsters: BTreeMap<String, DtoValue>,
) -> DtoValue {
    let safe_team2 = ensure_disjoint_team_hids(team1_units, team2_units);
    let build_team_dto = |units: &[CombatUnit]| -> DtoValue {
        let mut arr_hero = BTreeMap::new();
        for (idx, u) in units.iter().enumerate() {
            arr_hero.insert((idx + 1).to_string(), u.to_unit_dto());
        }
        DtoValue::map([
            ("curRage", DtoValue::from(0u32)),
            ("rageMax", DtoValue::from(100u32)),
            ("morale", DtoValue::from(0u32)),
            ("purpleGold_morale", DtoValue::from(0u32)),
            ("jobLv", DtoValue::from(0u32)),
            ("jobAttrs", DtoValue::Map(BTreeMap::new())),
            ("arrHero", DtoValue::Map(arr_hero)),
            ("arrGodAnimalInfo", DtoValue::Map(BTreeMap::new())),
            ("arrGodAnimalSkill", DtoValue::Map(BTreeMap::new())),
            ("arrTopAnimalInfo", DtoValue::Map(BTreeMap::new())),
            ("arrTopAnimalSkill", DtoValue::Map(BTreeMap::new())),
            ("beautySkill", DtoValue::Array(Vec::new())),
            ("schemeSkill", DtoValue::Map(BTreeMap::new())),
            ("militarySkill", DtoValue::Map(BTreeMap::new())),
        ])
    };

    // `FightProxy.lua:168-174` converts `index_team = tonumber(index_team)` and indexes
    // `battleInfo["arrTeam2"][index_team]` with an INTEGER key (1), so `arrTeam1`/`arrTeam2`
    // MUST be AMF3 dense arrays (Lua 1-based integer-indexed tables), NOT string-keyed maps!
    let battle_info = DtoValue::map([
        ("isPVP", DtoValue::from(if is_pvp { 1u32 } else { 0u32 })),
        ("replaceInfo", DtoValue::array([DtoValue::from(0u32)])),
        ("arrTeam1", DtoValue::array([build_team_dto(team1_units)])),
        ("arrTeam2", DtoValue::array([build_team_dto(&safe_team2)])),
        ("extraMonster", DtoValue::Map(extra_monsters)),
        ("skillRate", DtoValue::Map(BTreeMap::new())),
    ]);

    let seed1 = ((brid.wrapping_mul(1_103_515_245).wrapping_add(12_345)) & 0x7FFF_FFFF).max(1);
    let seed2 = ((seed1.wrapping_mul(1_103_515_245).wrapping_add(54_321)) & 0x7FFF_FFFF).max(1);

    let mut user_info_map = BTreeMap::new();
    user_info_map.insert("1".to_owned(), user1_dto);
    user_info_map.insert("2".to_owned(), user2_dto);

    DtoValue::map([
        ("brid", DtoValue::from(brid)),
        ("atkTurn", DtoValue::from(1u32)),
        (
            "arrSeed",
            DtoValue::array([DtoValue::from(seed1), DtoValue::from(seed2)]),
        ),
        ("drop", build_copy_drop_dto(drops)),
        ("battleInfo", battle_info),
        ("userInfo", DtoValue::Map(user_info_map)),
    ])
}

/// Runs a deterministic turn-based battle (`round_limit = 20`) and constructs both the
/// Phase 1 `serverData` DTO and the Phase 2 / Type B `fightReport` DTO (`Section 1.3` & `1.4`).
#[allow(clippy::too_many_arguments)]
pub fn simulate_battle(
    brid: u64,
    is_pvp: bool,
    initial_team1: &[CombatUnit],
    initial_team2: &[CombatUnit],
    user1_dto: DtoValue,
    user2_dto: DtoValue,
    drops: &[RewardEntry],
) -> SimulatedBattle {
    simulate_battle_with_extra(
        brid,
        is_pvp,
        initial_team1,
        initial_team2,
        user1_dto,
        user2_dto,
        drops,
        BTreeMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn simulate_battle_with_extra(
    brid: u64,
    is_pvp: bool,
    initial_team1: &[CombatUnit],
    initial_team2: &[CombatUnit],
    user1_dto: DtoValue,
    user2_dto: DtoValue,
    drops: &[RewardEntry],
    extra_monsters: BTreeMap<String, DtoValue>,
) -> SimulatedBattle {
    let safe_initial_t2 = ensure_disjoint_team_hids(initial_team1, initial_team2);
    let server_attack_dto = build_attack_server_dto_with_extra(
        brid,
        is_pvp,
        initial_team1,
        &safe_initial_t2,
        user1_dto,
        user2_dto,
        drops,
        extra_monsters,
    );

    let mut t1 = initial_team1.to_vec();
    let mut t2 = safe_initial_t2;
    let mut steps = Vec::new();
    let round_limit = 20u32;
    let mut round = 0u32;
    let mut attack_round_counter = 0u32;

    while round < round_limit
        && t1.iter().any(CombatUnit::is_alive)
        && t2.iter().any(CombatUnit::is_alive)
    {
        round += 1;
        for slot in 0..6usize {
            // Team 1 unit at `slot` attacks first alive Team 2 unit
            if let Some(a_idx) = t1
                .iter()
                .position(|u| u.is_alive() && u.position as usize == slot)
            {
                if let Some(d_idx) = t2.iter().position(CombatUnit::is_alive) {
                    attack_round_counter += 1;
                    let use_rage = t1[a_idx].cur_rage >= t1[a_idx].rage_cost;
                    let (skill_id, skill_index) = if use_rage {
                        t1[a_idx].cur_rage -= t1[a_idx].rage_cost;
                        (t1[a_idx].rage_skill_id, 2u32)
                    } else {
                        t1[a_idx].cur_rage = (t1[a_idx].cur_rage + 50).min(t1[a_idx].max_rage);
                        (t1[a_idx].normal_skill_id, 1u32)
                    };
                    let base_dmg = (t1[a_idx].atk - t2[d_idx].pdef / 2)
                        .max(t1[a_idx].atk / 5)
                        .max(1);
                    let dmg = if use_rage {
                        base_dmg * 22 / 10
                    } else {
                        base_dmg
                    };
                    t2[d_idx].cur_hp = (t2[d_idx].cur_hp - dmg).max(0);
                    t1[a_idx].damage_dealt += dmg;
                    t2[d_idx].damage_taken += dmg;
                    if t2[d_idx].cur_hp == 0 {
                        t1[a_idx].kills += 1;
                    }
                    steps.push(BattleStep {
                        round,
                        attack_round: attack_round_counter,
                        attacker_hid: t1[a_idx].hid,
                        defender_hid: t2[d_idx].hid,
                        skill_id,
                        skill_index,
                        is_rage_skill: use_rage,
                        damage: dmg,
                        defender_hp_after: t2[d_idx].cur_hp,
                    });
                    if !t2.iter().any(CombatUnit::is_alive) {
                        break;
                    }
                }
            }

            // Team 2 unit at `slot` attacks first alive Team 1 unit
            if let Some(a_idx) = t2
                .iter()
                .position(|u| u.is_alive() && u.position as usize == slot)
            {
                if let Some(d_idx) = t1.iter().position(CombatUnit::is_alive) {
                    attack_round_counter += 1;
                    let use_rage = t2[a_idx].cur_rage >= t2[a_idx].rage_cost;
                    let (skill_id, skill_index) = if use_rage {
                        t2[a_idx].cur_rage -= t2[a_idx].rage_cost;
                        (t2[a_idx].rage_skill_id, 2u32)
                    } else {
                        t2[a_idx].cur_rage = (t2[a_idx].cur_rage + 50).min(t2[a_idx].max_rage);
                        (t2[a_idx].normal_skill_id, 1u32)
                    };
                    let base_dmg = (t2[a_idx].atk - t1[d_idx].pdef / 2)
                        .max(t2[a_idx].atk / 5)
                        .max(1);
                    let dmg = if use_rage {
                        base_dmg * 20 / 10
                    } else {
                        base_dmg
                    };
                    t1[d_idx].cur_hp = (t1[d_idx].cur_hp - dmg).max(0);
                    t2[a_idx].damage_dealt += dmg;
                    t1[d_idx].damage_taken += dmg;
                    if t1[d_idx].cur_hp == 0 {
                        t2[a_idx].kills += 1;
                    }
                    steps.push(BattleStep {
                        round,
                        attack_round: attack_round_counter,
                        attacker_hid: t2[a_idx].hid,
                        defender_hid: t1[d_idx].hid,
                        skill_id,
                        skill_index,
                        is_rage_skill: use_rage,
                        damage: dmg,
                        defender_hp_after: t1[d_idx].cur_hp,
                    });
                    if !t1.iter().any(CombatUnit::is_alive) {
                        break;
                    }
                }
            }
        }
    }

    let is_win = !t2.iter().any(CombatUnit::is_alive) && t1.iter().any(CombatUnit::is_alive);
    let appraisal = if is_win { 50 } else { 10 };
    let dead_allies = t1.iter().filter(|u| !u.is_alive()).count();
    let stars = if !is_win {
        0
    } else if dead_allies == 0 {
        3
    } else if dead_allies == 1 {
        2
    } else {
        1
    };

    let arr_reaction_log = DtoValue::Array(
        steps
            .iter()
            .map(|s| {
                DtoValue::map([
                    ("round", DtoValue::from(s.round)),
                    ("attackRound", DtoValue::from(s.attack_round)),
                    ("atk", DtoValue::from(s.attacker_hid)),
                    ("skillIndex", DtoValue::from(s.skill_index)),
                    ("skillId", DtoValue::from(s.skill_id)),
                    (
                        "arrReaction",
                        DtoValue::array([DtoValue::map([
                            ("defender", DtoValue::from(s.defender_hid)),
                            ("damage", DtoValue::from(s.damage)),
                            ("curHp", DtoValue::from(s.defender_hp_after)),
                        ])]),
                    ),
                ])
            })
            .collect(),
    );

    let rage_queue = DtoValue::Array(
        steps
            .iter()
            .filter(|s| s.is_rage_skill)
            .map(|s| {
                DtoValue::map([
                    ("round", DtoValue::from(s.round)),
                    ("attackRound", DtoValue::from(s.attack_round)),
                    ("attackRoundNum", DtoValue::from(s.attack_round)),
                    ("atk", DtoValue::from(s.attacker_hid)),
                    ("hid", DtoValue::from(s.attacker_hid)),
                    ("skillIndex", DtoValue::from(s.skill_index)),
                    ("skillId", DtoValue::from(s.skill_id)),
                    ("fireRageType", DtoValue::from(1u32)),
                    ("isUserJump", DtoValue::from(false)),
                    (
                        "arrReaction",
                        DtoValue::array([DtoValue::map([
                            ("defender", DtoValue::from(s.defender_hid)),
                            ("damage", DtoValue::from(s.damage)),
                            ("curHp", DtoValue::from(s.defender_hp_after)),
                        ])]),
                    ),
                ])
            })
            .collect(),
    );

    let team_res_dto = |units: &[CombatUnit]| -> DtoValue {
        DtoValue::Array(
            units
                .iter()
                .map(|u| {
                    let cost_hp = (u.max_hp - u.cur_hp).max(0);
                    DtoValue::map([
                        ("hid", DtoValue::from(u.hid)),
                        ("curHp", DtoValue::from(u.cur_hp)),
                        ("maxHp", DtoValue::from(u.max_hp)),
                        ("costHp", DtoValue::from(cost_hp)),
                        ("curRage", DtoValue::from(u.cur_rage)),
                        ("curGildedEnergy", DtoValue::from(0u32)),
                    ])
                })
                .collect(),
        )
    };

    // Section 1.4: `heroPercentInfo` MUST be a flat 1-indexed Array across all units!
    let hero_percent_info = DtoValue::Array(
        t1.iter()
            .chain(t2.iter())
            .map(|u| {
                let hp_pct = ((u.cur_hp.max(0) * 100) / u.max_hp.max(1)).clamp(0, 100);
                let rage_pct =
                    ((i64::from(u.cur_rage.max(0)) * 100) / i64::from(u.max_rage.max(1))).clamp(0, 100);
                DtoValue::map([
                    ("hid", DtoValue::from(u.hid)),
                    ("hp_percent", DtoValue::from(hp_pct)),
                    ("rage_percent", DtoValue::from(rage_pct)),
                ])
            })
            .collect(),
    );

    // Section 1.4: `statisticalDataInfo` MUST match `StatisticsPanel.lua:45-53`!
    let build_stat_team = |units: &[CombatUnit], is_enemy: bool| -> DtoValue {
        let all_damage: i64 = units.iter().map(|u| u.damage_dealt).sum();
        let info: Vec<DtoValue> = units
            .iter()
            .map(|u| {
                DtoValue::map([
                    ("isEnemy", DtoValue::from(is_enemy)),
                    ("hid", DtoValue::from(u.hid)),
                    ("htid", DtoValue::from(u.htid)),
                    ("dress_id", DtoValue::from(u.dress_id)),
                    ("awake_rank", DtoValue::from(u.awake_rank)),
                    ("awake_level", DtoValue::from(u.awake_level)),
                    ("numOfCure", DtoValue::from(0i64)),
                    ("numOfDamage", DtoValue::from(u.damage_dealt)),
                    ("numOfBeDamage", DtoValue::from(u.damage_taken)),
                    ("numOfKill", DtoValue::from(u.kills)),
                ])
            })
            .collect();
        DtoValue::map([
            ("allCure", DtoValue::from(0i64)),
            ("allDamage", DtoValue::from(all_damage)),
            ("info", DtoValue::Array(info)),
        ])
    };

    let statistical_data_info = DtoValue::map([
        ("team1", build_stat_team(&t1, false)),
        ("team2", build_stat_team(&t2, true)),
    ]);

    let fight_base_data = DtoValue::map([
        ("bgPic", DtoValue::array([DtoValue::from(1u32)])),
        ("appearance_type", DtoValue::Array(Vec::new())),
        ("fightCondition", DtoValue::Array(Vec::new())),
        ("showHero", DtoValue::Array(Vec::new())),
        ("isJump", DtoValue::from(true)),
    ]);

    let fight_report_dto = DtoValue::map([
        ("brid", DtoValue::from(brid)),
        ("appraisal", DtoValue::from(appraisal)),
        ("result", DtoValue::from(if is_win { 1u32 } else { 0u32 })),
        ("isWin", DtoValue::from(is_win)),
        ("round", DtoValue::from(round.max(1))),
        ("attackRound", DtoValue::from(attack_round_counter.max(1))),
        ("runTime", DtoValue::from(0.01f64)),
        ("svnVersion", DtoValue::from(0u32)),
        ("csvSvnVersion", DtoValue::from(0u32)),
        ("fightBaseData", fight_base_data),
        ("serverData", server_attack_dto.clone()),
        ("arrReaction", arr_reaction_log),
        ("rageQueue", rage_queue),
        (
            "heroResoultInfo",
            DtoValue::array([DtoValue::map([
                ("team1", team_res_dto(&t1)),
                ("team2", team_res_dto(&t2)),
            ])]),
        ),
        ("heroPercentInfo", hero_percent_info),
        ("statisticalDataInfo", statistical_data_info),
    ]);

    SimulatedBattle {
        brid,
        is_win,
        appraisal,
        stars,
        rounds: round.max(1),
        steps,
        server_attack_dto,
        fight_report_dto,
    }
}

pub fn extract_player_combat_units(player: &PlayerState) -> Vec<CombatUnit> {
    let mut units = Vec::new();
    for (slot, &hid) in player.roster.formation.iter().enumerate() {
        if hid != 0 {
            if let Some(hero) = player.roster.heroes.get(&hid) {
                units.push(CombatUnit::from_hero(hero, slot as u32));
            }
        }
    }
    if units.is_empty() {
        let fallback_protagonist =
            HeroInstance::from_template(10_000_001, player.utid.max(1), player.level.max(1));
        units.push(CombatUnit::from_hero(&fallback_protagonist, 0));
    }
    units
}

fn normalize_protagonist_utid(utid: u32, uid: u64) -> u32 {
    if (1..=40).contains(&utid) {
        utid
    } else {
        1 + (uid % 2) as u32
    }
}

pub fn build_user_battle_dto(
    uid: u64,
    uname: &str,
    level: u32,
    vip: u32,
    fight_force: u64,
    dress_id: u32,
) -> DtoValue {
    build_user_battle_dto_with_utid(uid, uname, 1, level, vip, fight_force, dress_id)
}

pub fn build_user_battle_dto_with_utid(
    uid: u64,
    uname: &str,
    utid: u32,
    level: u32,
    vip: u32,
    fight_force: u64,
    dress_id: u32,
) -> DtoValue {
    DtoValue::map([
        ("uid", DtoValue::from(uid)),
        ("uname", DtoValue::from(uname)),
        ("utid", DtoValue::from(normalize_protagonist_utid(utid, uid))),
        ("level", DtoValue::from(level.max(1))),
        ("vip", DtoValue::from(vip)),
        ("fight_force", DtoValue::from(fight_force)),
        ("dress_id", DtoValue::from(dress_id)),
        ("quality", DtoValue::from(4u32)),
        ("soul_stone_power", DtoValue::from(0u32)),
        ("soulJadeQi", DtoValue::from(0u32)),
        ("generalBookAttrFightForce", DtoValue::from(0u32)),
    ])
}

// ============================================================================
// Section 2.1: Normal Copy, TimeMachine Copy & Elite Copy (`CopyCampaignEngine`)
// ============================================================================

/// Returns the exact stronghold IDs for a chapter from `copy/copy.json` & `copy_small/copy_elite.json`
/// (e.g. Chapter `1001` has 5 stages `[100101, 100102, 100103, 100105, 100106]` — `100104` does NOT exist!).
pub fn chapter_stage_ids(chapter_id: u32) -> Vec<u32> {
    match chapter_id {
        1000 => vec![100_001],
        1001 => vec![100_101, 100_102, 100_103, 100_105, 100_106],
        1002 => (1..=6).map(|i| 100_200 + i).collect(),
        1003 => (1..=8).map(|i| 100_300 + i).collect(),
        1111 => (1..=30).map(|i| 111_100 + i).collect(),
        1004..=1204 => (1..=10).map(|i| chapter_id * 100 + i).collect(),
        // Elite Copy (`copy_small/copy_elite.json`: `2001`..`2002` have 3 stages, `2003`..`2170` have 4 stages)
        2001 | 2002 => (1..=3).map(|i| chapter_id * 100 + i).collect(),
        2003..=2170 => (1..=4).map(|i| chapter_id * 100 + i).collect(),
        _ => Vec::new(),
    }
}

/// Returns the exact Time Machine stronghold IDs from `timeMachine_copy/timeMachine_copy.json` (`1001..=1150`, 10 stages each).
pub fn tm_chapter_stage_ids(chapter_id: u32) -> Vec<u32> {
    match chapter_id {
        1001..=1150 => (1..=10).map(|i| chapter_id * 100 + i).collect(),
        _ => chapter_stage_ids(chapter_id),
    }
}

/// Returns the exact `open_copy_id` unlocked upon clearing the final stronghold of `chapter_id`.
pub fn next_open_chapter_id(chapter_id: u32) -> Option<u32> {
    match chapter_id {
        1000..=1203 => Some(chapter_id + 1),
        1204 => None,
        2001..=2169 => Some(chapter_id + 1),
        2170 => None,
        _ => None,
    }
}

/// Returns the exact `score_require` star chest thresholds from `copy/copy.json` & `copy_elite.json`.
pub fn chapter_star_thresholds(chapter_id: u32) -> &'static [u32] {
    match chapter_id {
        1000 => &[],
        1001 => &[5, 10, 15],
        1002 => &[6, 12, 18],
        1003 => &[8, 16, 24],
        1111 => &[30, 60, 90],
        1004..=1204 => &[10, 20, 30],
        2001 | 2002 => &[9],
        2003..=2170 => &[12],
        _ => &[10, 20, 30],
    }
}

#[derive(Debug, Clone, Default)]
pub struct StageRecord {
    pub stars: u32,
    pub attacks_today: u32,
    pub resets_today: u32,
    pub box_claimed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ChapterProgress {
    pub stages: BTreeMap<u32, StageRecord>,
    /// Bitmask of claimed chapter star chests (`box_idx` `0..=2`).
    pub prize_mask: u32,
}

#[derive(Debug, Clone)]
pub struct PendingStageBattle {
    pub brid: u64,
    pub is_tm: bool,
    pub chapter_id: u32,
    pub copy_id: u32,
    pub sim: SimulatedBattle,
    pub drops: Vec<RewardEntry>,
}

/// Manages Normal/Elite/Celebrity/TimeMachine campaign progression, `copy.attack`, `copy.pass`,
/// `copy.sweep`, `copy.fetchPrize`, `copy.fetchBoxReward`, `copy.resetAtk`, and `battle.getRecord`.
#[derive(Debug, Clone)]
pub struct CopyCampaignEngine {
    next_brid: u64,
    /// `(uid, is_tm, copy_type) -> (chapter_id -> ChapterProgress)`
    progress: BTreeMap<(u64, bool, u32), BTreeMap<u32, ChapterProgress>>,
    fresher_reward_index: BTreeMap<u64, u32>,
    famous_pass_times: BTreeMap<u64, u32>,
    pending_battles: BTreeMap<(u64, bool), PendingStageBattle>,
    battle_records: BTreeMap<u64, SimulatedBattle>,
}

impl Default for CopyCampaignEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CopyCampaignEngine {
    pub const EXEC_COST_PER_STAGE: u32 = 6;
    pub const ELITE_EXEC_COST_PER_STAGE: u32 = 12;
    pub const MAX_DAILY_ATTACKS: u32 = 10;
    pub const MAX_ELITE_DAILY_ATTACKS: u32 = 3;

    pub fn new() -> Self {
        Self {
            next_brid: 700_001,
            progress: BTreeMap::new(),
            fresher_reward_index: BTreeMap::new(),
            famous_pass_times: BTreeMap::new(),
            pending_battles: BTreeMap::new(),
            battle_records: BTreeMap::new(),
        }
    }

    pub fn alloc_brid(&mut self) -> u64 {
        let id = self.next_brid;
        self.next_brid += 1;
        id
    }

    pub fn record_battle(&mut self, sim: SimulatedBattle) {
        self.battle_records.insert(sim.brid, sim);
    }

    pub fn get_record(&self, brid: u64) -> Option<&SimulatedBattle> {
        self.battle_records.get(&brid)
    }

    pub fn get_record_blob(&self, brid: u64) -> Option<Vec<u8>> {
        self.battle_records
            .get(&brid)
            .map(SimulatedBattle::to_amf3_report_bytes)
    }

    pub fn get_zlib_record_blob(&self, brid: u64) -> Option<Vec<u8>> {
        self.battle_records
            .get(&brid)
            .map(SimulatedBattle::to_zlib_amf3_report_bytes)
    }

    fn copy_type_for_chapter(chapter_id: u32) -> u32 {
        if (2001..3000).contains(&chapter_id) {
            2
        } else if chapter_id >= 3000 {
            3
        } else {
            1
        }
    }

    fn max_daily_attacks_for_chapter(chapter_id: u32) -> u32 {
        if Self::copy_type_for_chapter(chapter_id) == 2 {
            Self::MAX_ELITE_DAILY_ATTACKS
        } else {
            Self::MAX_DAILY_ATTACKS
        }
    }

    /// Resolves authentic per-stage daily attack/sweep limit from `copy.db:strongh.default_limit`
    /// (or `timeMachine_copy.db:timeMachine_strongh.default_limit` under `is_tm`), falling back
    /// to chapter defaults (`10` normal / `3` elite) only when `default_limit` is absent.
    pub fn max_daily_attacks_for_stage(chapter_id: u32, copy_id: u32, is_tm: bool) -> u32 {
        gserver_data::strongh_daily_limit(copy_id, is_tm)
            .filter(|&lim| lim > 0)
            .unwrap_or_else(|| Self::max_daily_attacks_for_chapter(chapter_id))
    }

    fn exec_cost_for_chapter(chapter_id: u32) -> u32 {
        if Self::copy_type_for_chapter(chapter_id) == 2 {
            Self::ELITE_EXEC_COST_PER_STAGE
        } else {
            Self::EXEC_COST_PER_STAGE
        }
    }

    fn ensure_player_chapters(
        &mut self,
        uid: u64,
        is_tm: bool,
        copy_type: u32,
    ) -> &mut BTreeMap<u32, ChapterProgress> {
        let chapters = self.progress.entry((uid, is_tm, copy_type)).or_default();
        match copy_type {
            1 => {
                chapters.entry(1001).or_default();
            }
            2 => {
                chapters.entry(2001).or_default();
            }
            _ => {}
        }
        chapters
    }

    /// Returns `copy.getList` (`args = [copyType]`) matching `CopyData:parseData` & `EliteCopyData:parseData`.
    pub fn get_list(&mut self, uid: u64, copy_type: u32) -> DtoValue {
        self.get_list_ext(uid, copy_type, false)
    }

    pub fn get_list_ext(&mut self, uid: u64, copy_type: u32, is_tm: bool) -> DtoValue {
        let fresher_idx = self.fresher_reward_index.get(&uid).copied().unwrap_or(0);
        let chapters = self.ensure_player_chapters(uid, is_tm, copy_type);
        let mut copy_data = BTreeMap::new();
        for (&chap_id, chap) in chapters.iter() {
            let total_star: u32 = chap.stages.values().map(|s| s.stars).sum();
            let passed_count = chap.stages.values().filter(|s| s.stars > 0).count() as u32;
            let box_num = chap.stages.values().filter(|s| s.box_claimed).count() as u32;
            copy_data.insert(
                chap_id.to_string(),
                DtoValue::map([
                    ("star", DtoValue::from(total_star)),
                    ("score", DtoValue::from(total_star)),
                    ("prize", DtoValue::from(chap.prize_mask)),
                    ("prized_num", DtoValue::from(chap.prize_mask)),
                    ("pass_strongh", DtoValue::from(passed_count)),
                    ("box_reward_num", DtoValue::from(box_num)),
                ]),
            );
        }
        DtoValue::map([
            ("fresherRewardIndex", DtoValue::from(fresher_idx)),
            ("copyData", DtoValue::Map(copy_data)),
        ])
    }

    /// Returns `copy.getCopy` (`args = [chapterId]`) stage details matching `CopyInfoDataController:_initChapterData`.
    /// Emits accurate `va_copy` (`pass = attacks_today`, never fabricating fake 3-star clears on uncleared stages!)
    /// alongside `va_copy_info`, `score`, `prize`, and `prized_num`.
    pub fn get_chapter(&mut self, uid: u64, chapter_id: u32) -> DtoValue {
        self.get_chapter_ext(uid, chapter_id, false)
    }

    pub fn get_chapter_ext(&mut self, uid: u64, chapter_id: u32, is_tm: bool) -> DtoValue {
        let copy_type = Self::copy_type_for_chapter(chapter_id);
        let chapters = self.ensure_player_chapters(uid, is_tm, copy_type);
        let chap_opt = chapters.get(&chapter_id);
        let total_score: u32 =
            chap_opt.map_or(0, |chap| chap.stages.values().map(|s| s.stars).sum());
        let prize_mask = chap_opt.map_or(0, |chap| chap.prize_mask);
        let mut strongholds = BTreeMap::new();
        let mut va_copy = BTreeMap::new();

        if let Some(chap) = chap_opt {
            for (&copy_id, rec) in &chap.stages {
                let daily_cap = Self::max_daily_attacks_for_stage(chapter_id, copy_id, is_tm);
                let total_allowed = (rec.resets_today + 1) * daily_cap;
                let less_num = total_allowed.saturating_sub(rec.attacks_today);
                let star_status = if chapter_id < 2001 {
                    0u32
                } else if rec.stars >= 3 {
                    7u32
                } else if rec.stars == 2 {
                    3u32
                } else if rec.stars == 1 {
                    1u32
                } else {
                    0u32
                };
                strongholds.insert(
                    copy_id.to_string(),
                    DtoValue::map([
                        ("copy_id", DtoValue::from(copy_id)),
                        ("star", DtoValue::from(rec.stars)),
                        ("less_num", DtoValue::from(less_num)),
                        ("pass", DtoValue::from(rec.attacks_today)),
                        ("reset_num", DtoValue::from(rec.resets_today)),
                        (
                            "box_status",
                            DtoValue::from(if rec.box_claimed {
                                2u32
                            } else if rec.stars > 0 {
                                1u32
                            } else {
                                0u32
                            }),
                        ),
                    ]),
                );
                va_copy.insert(
                    copy_id.to_string(),
                    DtoValue::map([
                        ("reset", DtoValue::from(rec.resets_today)),
                        ("normal_star", DtoValue::from(rec.stars)),
                        ("star_status", DtoValue::from(star_status)),
                        // `CopyInfoDataController`: `canDefeatNum = (reset + 1) * limit - pass`!
                        ("pass", DtoValue::from(rec.attacks_today)),
                        (
                            "box_reward",
                            DtoValue::from(if rec.box_claimed { 1u32 } else { 0u32 }),
                        ),
                    ]),
                );
            }
        }

        DtoValue::map([
            ("chapter_id", DtoValue::from(chapter_id)),
            ("score", DtoValue::from(total_score)),
            ("prize", DtoValue::from(prize_mask)),
            ("prized_num", DtoValue::from(prize_mask)),
            ("va_copy", DtoValue::Map(va_copy)),
            ("va_copy_info", DtoValue::Map(strongholds)),
        ])
    }

    fn validate_stage_in_chapter(chapter_id: u32, copy_id: u32, allow_tm: bool) -> bool {
        if chapter_id < 1000 || copy_id < 100_000 || copy_id / 100 != chapter_id {
            return false;
        }
        let valid_normal = chapter_stage_ids(chapter_id);
        if valid_normal.contains(&copy_id) {
            return true;
        }
        allow_tm && tm_chapter_stage_ids(chapter_id).contains(&copy_id)
    }

    fn validate_stage_unlocked(
        &mut self,
        uid: u64,
        chapter_id: u32,
        copy_id: u32,
        is_tutorial_before_login: bool,
        is_tm: bool,
    ) -> Result<(), &'static str> {
        if !Self::validate_stage_in_chapter(chapter_id, copy_id, is_tm) {
            return Err("invalid_copy_stage");
        }
        if is_tutorial_before_login || chapter_id == 1000 {
            return Ok(());
        }
        let copy_type = Self::copy_type_for_chapter(chapter_id);
        let stage_list = if is_tm {
            tm_chapter_stage_ids(chapter_id)
        } else {
            chapter_stage_ids(chapter_id)
        };
        let Some(stage_idx) = stage_list.iter().position(|&id| id == copy_id) else {
            return Err("invalid_copy_stage");
        };

        let chapters = self.ensure_player_chapters(uid, is_tm, copy_type);
        let already_cleared_target = chapters
            .get(&chapter_id)
            .and_then(|c| c.stages.get(&copy_id))
            .is_some_and(|r| r.stars > 0);
        if already_cleared_target {
            return Ok(());
        }

        // Chapter gate: starting chapters (`1001` normal, `2001` elite) are open from the start;
        // subsequent chapters require clearing the previous chapter's final stronghold.
        let is_starting_chapter = (copy_type == 1 && chapter_id == 1001)
            || (copy_type == 2 && chapter_id == 2001);
        if !is_starting_chapter {
            let prev_chapter = chapter_id.saturating_sub(1);
            let prev_stages = if is_tm {
                tm_chapter_stage_ids(prev_chapter)
            } else {
                chapter_stage_ids(prev_chapter)
            };
            let prev_chapter_cleared = prev_stages.last().copied().is_some_and(|last_stage| {
                chapters
                    .get(&prev_chapter)
                    .and_then(|c| c.stages.get(&last_stage))
                    .is_some_and(|r| r.stars > 0)
            });
            if !prev_chapter_cleared {
                return Err("chapter_locked");
            }
        }

        // Stronghold gate (`require_strongh_id`): each stage after the first requires the prior stage cleared.
        if stage_idx > 0 {
            let prev_stage = stage_list[stage_idx - 1];
            let prev_stage_cleared = chapters
                .get(&chapter_id)
                .and_then(|c| c.stages.get(&prev_stage))
                .is_some_and(|r| r.stars > 0);
            if !prev_stage_cleared {
                return Err("stage_locked");
            }
        }
        Ok(())
    }

    /// Starts a PvE stage fight (`copy.attack`, `timeMachineCopy.attack`, or `user.beforLoginBattle`),
    /// returning crash-proof `serverData` (`brid`, `arrSeed`, `atkTurn`, `drop`, `battleInfo`, `userInfo` map).
    pub fn attack_stage(
        &mut self,
        player: &PlayerState,
        chapter_id: u32,
        copy_id: u32,
        is_tutorial_before_login: bool,
    ) -> Result<DtoValue, &'static str> {
        self.attack_stage_ext(player, chapter_id, copy_id, is_tutorial_before_login, false)
    }

    pub fn attack_tm_stage(
        &mut self,
        player: &PlayerState,
        chapter_id: u32,
        copy_id: u32,
    ) -> Result<DtoValue, &'static str> {
        self.attack_stage_ext(player, chapter_id, copy_id, false, true)
    }

    fn attack_stage_ext(
        &mut self,
        player: &PlayerState,
        chapter_id: u32,
        copy_id: u32,
        is_tutorial_before_login: bool,
        is_tm: bool,
    ) -> Result<DtoValue, &'static str> {
        self.validate_stage_unlocked(
            player.uid,
            chapter_id,
            copy_id,
            is_tutorial_before_login,
            is_tm,
        )?;
        let copy_type = Self::copy_type_for_chapter(chapter_id);
        let exec_cost = Self::exec_cost_for_chapter(chapter_id);
        let daily_cap = Self::max_daily_attacks_for_stage(chapter_id, copy_id, is_tm);

        if !is_tutorial_before_login {
            if player.execution < exec_cost {
                return Err("not_enough_execution");
            }
            let (attacks_today, resets_today) = self
                .progress
                .get(&(player.uid, is_tm, copy_type))
                .and_then(|chaps| chaps.get(&chapter_id))
                .and_then(|chap| chap.stages.get(&copy_id))
                .map_or((0, 0), |rec| (rec.attacks_today, rec.resets_today));
            let max_today = resets_today.saturating_add(1).saturating_mul(daily_cap);
            if attacks_today >= max_today {
                return Err("attack_limit_reached");
            }
        }

        let brid = self.alloc_brid();
        let stage_idx = (copy_id % 100).max(1);
        let base_chap = if copy_type == 2 { 2001 } else { 1001 };
        let monster_lv = if is_tutorial_before_login {
            1
        } else {
            ((chapter_id.saturating_sub(base_chap)) * 5 + stage_idx).max(1)
        };

        let team1 = extract_player_combat_units(player);
        let team2 = build_stage_team2(copy_id, 90_000_001, monster_lv);

        let drops = vec![
            RewardEntry::Copper(1_500 + i64::from(stage_idx) * 250),
            RewardEntry::HeroSoul(50 + u64::from(stage_idx) * 10),
            RewardEntry::Item { tid: 17002, qty: 1 },
        ];

        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(
            0,
            &format!("StageBoss_{copy_id}"),
            monster_lv,
            0,
            u64::from(monster_lv) * 1_500,
            0,
        );

        let extra_monsters = build_stage_extra_monsters(copy_id, &team1, monster_lv);
        let sim = simulate_battle_with_extra(
            brid,
            false,
            &team1,
            &team2,
            u1,
            u2,
            &drops,
            extra_monsters,
        );
        let mut attack_dto = sim.server_attack_dto.clone();
        if let DtoValue::Map(ref mut m) = attack_dto {
            m.insert("ret".to_owned(), DtoValue::from("ok"));
            m.insert("appraisal".to_owned(), DtoValue::from(sim.appraisal));
            m.insert(
                "fightRet".to_owned(),
                DtoValue::Bytes(sim.to_amf3_report_bytes()),
            );
        }
        self.battle_records.insert(brid, sim.clone());
        self.pending_battles.insert(
            (player.uid, is_tm),
            PendingStageBattle {
                brid,
                is_tm,
                chapter_id,
                copy_id,
                sim,
                drops,
            },
        );
        Ok(attack_dto)
    }

    /// Settles a cleared stage (`copy.pass`, `args = [chapterId, copyId, fightInfo]`), deducting
    /// execution, awarding stars/exp/drops, unlocking `open_copy_id` ONLY when the chapter's real
    /// final stronghold is cleared (`100106`, `100206`, `100308`, `111130`, `XXXX10`), and emitting pushes.
    pub fn pass_stage(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.pass_stage_ext(player, chapter_id, copy_id, now_ts, false)
    }

    pub fn pass_tm_stage(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.pass_stage_ext(player, chapter_id, copy_id, now_ts, true)
    }

    fn pass_stage_ext(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
        is_tm: bool,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.validate_stage_unlocked(player.uid, chapter_id, copy_id, false, is_tm)?;
        let copy_type = Self::copy_type_for_chapter(chapter_id);
        let exec_cost = Self::exec_cost_for_chapter(chapter_id);
        let daily_cap = Self::max_daily_attacks_for_stage(chapter_id, copy_id, is_tm);
        if player.execution < exec_cost {
            return Err("not_enough_execution");
        }
        let (attacks_today, resets_today) = self
            .progress
            .get(&(player.uid, is_tm, copy_type))
            .and_then(|chaps| chaps.get(&chapter_id))
            .and_then(|chap| chap.stages.get(&copy_id))
            .map_or((0, 0), |rec| (rec.attacks_today, rec.resets_today));
        let max_today = resets_today.saturating_add(1).saturating_mul(daily_cap);
        if attacks_today >= max_today {
            return Err("attack_limit_reached");
        }

        let pending = match self.pending_battles.remove(&(player.uid, is_tm)) {
            Some(p) if p.chapter_id == chapter_id && p.copy_id == copy_id && p.is_tm == is_tm => p,
            _ => {
                let _ = self.attack_stage_ext(player, chapter_id, copy_id, false, is_tm)?;
                self.pending_battles
                    .remove(&(player.uid, is_tm))
                    .ok_or("no_active_battle")?
            }
        };

        if !pending.sim.is_win {
            return Ok((
                DtoValue::map([
                    ("battle_result", DtoValue::from(0u32)),
                    ("star", DtoValue::from(0u32)),
                    ("star_status", DtoValue::from(0u32)),
                    ("drop", build_copy_drop_dto(&[])),
                ]),
                Vec::new(),
            ));
        }

        let mut staged_player = player.clone();
        let prev_progress = self.progress.get(&(staged_player.uid, is_tm, copy_type)).cloned();
        let prev_elite = if !is_tm && copy_type == 1 {
            self.progress.get(&(staged_player.uid, false, 2)).cloned()
        } else {
            None
        };

        staged_player.execution = staged_player.execution.saturating_sub(exec_cost);
        staged_player.execution_time = now_ts;
        let exp_gain = u64::from(staged_player.level.max(1)) * 60;
        Self::add_player_exp_with_level_up(&mut staged_player, exp_gain);

        let new_stars = pending.sim.stars.max(1);
        let stage_list = if is_tm {
            tm_chapter_stage_ids(chapter_id)
        } else {
            chapter_stage_ids(chapter_id)
        };
        let is_final_stage = stage_list.last().copied() == Some(copy_id);

        let mut unlocked_chapters = Vec::new();
        let chap_score = {
            let chapters = self.ensure_player_chapters(staged_player.uid, is_tm, copy_type);
            let chap = chapters.entry(chapter_id).or_default();
            let rec = chap.stages.entry(copy_id).or_default();
            rec.stars = rec.stars.max(new_stars);
            rec.attacks_today += 1;
            let total_score: u32 = chap.stages.values().map(|s| s.stars).sum();

            if is_final_stage {
                if let Some(next_chap) = next_open_chapter_id(chapter_id) {
                    if !chapters.contains_key(&next_chap) {
                        chapters.entry(next_chap).or_default();
                        unlocked_chapters.push(next_chap);
                    }
                }
            }
            total_score
        };

        // If clearing Normal chapter `1001`..`1170` final stage and level >= 26, ensure matching Elite chapter can open
        if !is_tm
            && copy_type == 1
            && is_final_stage
            && staged_player.level >= 26
            && (1001..=1170).contains(&chapter_id)
        {
            let elite_chap = chapter_id + 1000;
            let elite_chaps = self.ensure_player_chapters(staged_player.uid, false, 2);
            if elite_chap == 2001
                || elite_chaps
                    .get(&(elite_chap - 1))
                    .and_then(|prev| {
                        chapter_stage_ids(elite_chap - 1)
                            .last()
                            .and_then(|last_s| prev.stages.get(last_s))
                    })
                    .is_some_and(|r| r.stars > 0)
            {
                elite_chaps.entry(elite_chap).or_default();
            }
        }

        let mut pushes = match grant_rewards_to_player(&mut staged_player, &pending.drops, now_ts) {
            Ok(p) => p,
            Err(e) => {
                if let Some(prev) = prev_progress {
                    self.progress
                        .insert((staged_player.uid, is_tm, copy_type), prev);
                } else {
                    self.progress.remove(&(staged_player.uid, is_tm, copy_type));
                }
                if !is_tm && copy_type == 1 {
                    if let Some(prev_el) = prev_elite {
                        self.progress.insert((staged_player.uid, false, 2), prev_el);
                    } else {
                        self.progress.remove(&(staged_player.uid, false, 2));
                    }
                }
                self.pending_battles
                    .insert((staged_player.uid, is_tm), pending);
                return Err(e);
            }
        };
        *player = staged_player;
        pushes.insert(
            0,
            PlayerState::build_user_update_push(
                [
                    ("execution", DtoValue::from(player.execution)),
                    ("execution_time", DtoValue::from(player.execution_time)),
                    ("level", DtoValue::from(player.level)),
                    ("exp", DtoValue::from(player.exp)),
                    ("fight_force", DtoValue::from(player.fight_force())),
                ],
                now_ts,
            ),
        );

        let star_status = if chapter_id < 2001 {
            0u32
        } else if new_stars >= 3 {
            7u32
        } else if new_stars == 2 {
            3u32
        } else {
            1u32
        };
        let drop_dto = build_copy_drop_dto(&pending.drops);
        let new_copy_dto = DtoValue::Array(unlocked_chapters.into_iter().map(DtoValue::from).collect());
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("battle_result", DtoValue::from(1u32)),
            ("brid", DtoValue::from(pending.brid)),
            ("star", DtoValue::from(new_stars)),
            ("score", DtoValue::from(chap_score)),
            ("star_status", DtoValue::from(star_status)),
            ("exp", DtoValue::from(exp_gain)),
            ("drop", drop_dto.clone()),
            ("reward", drop_dto),
            ("new_copy_or_base", new_copy_dto),
            ("star_fragment", DtoValue::Map(BTreeMap::new())),
        ]);
        Ok((ret, pushes))
    }

    pub fn battle_fail(
        &mut self,
        uid: u64,
        chapter_id: u32,
        copy_id: u32,
    ) -> Result<DtoValue, &'static str> {
        self.battle_fail_ext(uid, chapter_id, copy_id, false)
    }

    pub fn battle_fail_ext(
        &mut self,
        uid: u64,
        chapter_id: u32,
        copy_id: u32,
        is_tm: bool,
    ) -> Result<DtoValue, &'static str> {
        if !Self::validate_stage_in_chapter(chapter_id, copy_id, is_tm) {
            return Err("invalid_copy_stage");
        }
        self.pending_battles.remove(&(uid, is_tm));
        Ok(DtoValue::map([("ret", DtoValue::from("ok"))]))
    }

    fn add_player_exp_with_level_up(player: &mut PlayerState, exp_gain: u64) {
        player.level = player.level.clamp(1, 200);
        if let Some(curve) = gserver_data::exp_curve_by_id(1) {
            let min_exp = curve.total_exp_for_level(player.level);
            player.exp = player.exp.max(min_exp).saturating_add(exp_gain);
            player.level = curve.level_from_total_exp(player.exp, player.level).min(200);
        } else {
            player.exp = player.exp.saturating_add(exp_gain);
            while player.level < 200 {
                let threshold = u64::from(player.level.max(1)) * 200;
                if player.exp >= threshold {
                    player.level = (player.level + 1).min(200);
                } else {
                    break;
                }
            }
        }
        let main_hid = player.roster.formation[0];
        if let Some(mh) = player.roster.heroes.get_mut(&main_hid) {
            let level_changed = mh.level != player.level;
            mh.level = player.level;
            mh.exp = player.exp;
            if level_changed {
                mh.recalculate_stats();
            }
        }
    }

    /// Sweeps a 3-star cleared stage (`copy.sweep` / `timeMachineCopy.sweep`, `args = [chapterId, copyId, num, isMultiple]`).
    /// Returns a **top-level 1-indexed `DtoValue::Array`** of per-sweep drop dictionaries so
    /// `CopySweepPanel.lua:79` (`if type(c) == "table" and c[1] then`) displays every sweep round!
    pub fn sweep_stage(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        sweep_num: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.sweep_stage_ext(player, chapter_id, copy_id, sweep_num, now_ts, false)
    }

    pub fn sweep_stage_ext(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        sweep_num: u32,
        now_ts: u64,
        is_tm: bool,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !Self::validate_stage_in_chapter(chapter_id, copy_id, is_tm) {
            return Err("invalid_copy_stage");
        }
        let copy_type = Self::copy_type_for_chapter(chapter_id);
        let exec_cost = Self::exec_cost_for_chapter(chapter_id);
        let daily_cap = Self::max_daily_attacks_for_stage(chapter_id, copy_id, is_tm);
        let n = sweep_num.clamp(1, daily_cap.max(1));
        let needed_exec = exec_cost.checked_mul(n).ok_or("not_enough_execution")?;
        if player.execution < needed_exec {
            return Err("not_enough_execution");
        }
        {
            let chapters = self.ensure_player_chapters(player.uid, is_tm, copy_type);
            let rec = chapters
                .get(&chapter_id)
                .and_then(|c| c.stages.get(&copy_id))
                .ok_or("stage_not_cleared")?;
            if rec.stars < 3 {
                return Err("requires_3_stars");
            }
            let max_today = rec
                .resets_today
                .saturating_add(1)
                .saturating_mul(daily_cap);
            if rec.attacks_today.saturating_add(n) > max_today {
                return Err("attack_limit_reached");
            }
        }

        let mut all_rewards = Vec::with_capacity(n as usize * 3);
        let mut round_drops = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let round_drop = [
                RewardEntry::Copper(1_800),
                RewardEntry::HeroSoul(50),
                RewardEntry::Item { tid: 17002, qty: 1 },
            ];
            all_rewards.extend_from_slice(&round_drop);
            round_drops.push(round_drop);
        }

        // Apply bag/reward grants before mutating execution/exp/level/attacks so `bag_full` rolls back cleanly.
        let mut pushes = grant_rewards_to_player(player, &all_rewards, now_ts)?;

        player.execution -= needed_exec;
        player.execution_time = now_ts;
        let mut sweep_rounds = Vec::with_capacity(n as usize);
        for round_drop in round_drops {
            let exp_per_round = u64::from(player.level.max(1)) * 60;
            Self::add_player_exp_with_level_up(player, exp_per_round);
            let mut drop_map = match build_copy_drop_dto(&round_drop) {
                DtoValue::Map(m) => m,
                _ => BTreeMap::new(),
            };
            drop_map.insert("exp".to_owned(), DtoValue::from(exp_per_round));
            drop_map.insert("extra".to_owned(), DtoValue::Map(BTreeMap::new()));
            sweep_rounds.push(DtoValue::Map(drop_map));
        }
        {
            let chapters = self.ensure_player_chapters(player.uid, is_tm, copy_type);
            if let Some(rec) = chapters
                .entry(chapter_id)
                .or_default()
                .stages
                .get_mut(&copy_id)
            {
                rec.attacks_today += n;
            }
        }

        pushes.insert(
            0,
            PlayerState::build_user_update_push(
                [
                    ("execution", DtoValue::from(player.execution)),
                    ("execution_time", DtoValue::from(player.execution_time)),
                    ("level", DtoValue::from(player.level)),
                    ("exp", DtoValue::from(player.exp)),
                    ("fight_force", DtoValue::from(player.fight_force())),
                ],
                now_ts,
            ),
        );

        Ok((DtoValue::Array(sweep_rounds), pushes))
    }

    /// Resets daily attack count on a stage (`copy.resetAtk` / `copy.resetCopyFightNum`, `args = [chapterId, copyId]`).
    pub fn reset_attack_count(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.reset_attack_count_ext(player, chapter_id, copy_id, now_ts, false)
    }

    pub fn reset_attack_count_ext(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
        is_tm: bool,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !Self::validate_stage_in_chapter(chapter_id, copy_id, is_tm) {
            return Err("invalid_copy_stage");
        }
        let copy_type = Self::copy_type_for_chapter(chapter_id);
        let cur_resets = self
            .progress
            .get(&(player.uid, is_tm, copy_type))
            .and_then(|chaps| chaps.get(&chapter_id))
            .and_then(|c| c.stages.get(&copy_id))
            .map_or(0, |r| r.resets_today);
        let cost = match cur_resets {
            0 => 20i64,
            1 => 50i64,
            _ => 100i64,
        };
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        player.gold -= cost;
        let chapters = self.ensure_player_chapters(player.uid, is_tm, copy_type);
        let rec = chapters
            .entry(chapter_id)
            .or_default()
            .stages
            .entry(copy_id)
            .or_default();
        rec.attacks_today = 0;
        rec.resets_today += 1;
        let resets_today = rec.resets_today;

        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("reset_num", DtoValue::from(resets_today)),
            ]),
            pushes,
        ))
    }

    pub fn reset_atk_num(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.reset_attack_count(player, chapter_id, copy_id, now_ts)
    }

    /// Claims a chapter star chest (`copy.fetchPrize`, `args = [chapterId, boxIdx0Based]`)
    /// using authentic `score_require` thresholds from `copy/copy.json` (`[5,10,15]`, `[6,12,18]`, `[8,16,24]`, `[10,20,30]`, `[30,60,90]`).
    pub fn fetch_chapter_prize(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        box_idx_zero_based: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.fetch_chapter_prize_ext(player, chapter_id, box_idx_zero_based, now_ts, false)
    }

    pub fn fetch_chapter_prize_ext(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        box_idx_zero_based: u32,
        now_ts: u64,
        is_tm: bool,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let valid_chapter = if is_tm {
            !tm_chapter_stage_ids(chapter_id).is_empty()
        } else {
            !chapter_stage_ids(chapter_id).is_empty()
        };
        if !valid_chapter {
            return Err("invalid_copy_stage");
        }
        let thresholds = chapter_star_thresholds(chapter_id);
        let Some(&req_stars) = thresholds.get(box_idx_zero_based as usize) else {
            return Err("invalid_box_idx");
        };
        let bit = 1u32 << box_idx_zero_based;
        let copy_type = Self::copy_type_for_chapter(chapter_id);

        let cur_stars = {
            let chapters = self.ensure_player_chapters(player.uid, is_tm, copy_type);
            let chap = chapters.entry(chapter_id).or_default();
            let cur_stars: u32 = chap.stages.values().map(|s| s.stars).sum();
            if cur_stars < req_stars {
                return Err("stars_not_enough");
            }
            if (chap.prize_mask & bit) != 0 {
                return Err("prize_already_claimed");
            }
            cur_stars
        };

        let reward = [
            RewardEntry::Gold(100 * i64::from(box_idx_zero_based + 1)),
            RewardEntry::Item { tid: 16012, qty: 1 },
        ];
        let pushes = grant_rewards_to_player(player, &reward, now_ts)?;
        let prize_mask = {
            let chapters = self.ensure_player_chapters(player.uid, is_tm, copy_type);
            let chap = chapters.entry(chapter_id).or_default();
            chap.prize_mask |= bit;
            chap.prize_mask
        };
        let reward_dto = DtoValue::Array(reward.iter().copied().map(RewardEntry::to_triplet_dto).collect());
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("prize", DtoValue::from(prize_mask)),
                ("prized_num", DtoValue::from(prize_mask)),
                ("score", DtoValue::from(cur_stars)),
                ("reward", reward_dto),
            ]),
            pushes,
        ))
    }

    pub fn get_prize(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        box_idx_zero_based: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.fetch_chapter_prize(player, chapter_id, box_idx_zero_based, now_ts)
    }

    /// Claims a stage point chest (`copy.fetchBoxReward`, `args = [chapterId, copyId]` -> `"ok"`).
    pub fn fetch_stage_box_reward(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.fetch_stage_box_reward_ext(player, chapter_id, copy_id, now_ts, false)
    }

    pub fn fetch_stage_box_reward_ext(
        &mut self,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
        is_tm: bool,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !Self::validate_stage_in_chapter(chapter_id, copy_id, is_tm) {
            return Err("invalid_copy_stage");
        }
        let copy_type = Self::copy_type_for_chapter(chapter_id);
        {
            let chapters = self.ensure_player_chapters(player.uid, is_tm, copy_type);
            let rec = chapters
                .entry(chapter_id)
                .or_default()
                .stages
                .get(&copy_id)
                .ok_or("stage_not_cleared")?;
            if rec.stars == 0 {
                return Err("stage_not_cleared");
            }
            if rec.box_claimed {
                return Err("box_already_claimed");
            }
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(50), RewardEntry::Copper(10_000)],
            now_ts,
        )?;
        if let Some(rec) = self
            .ensure_player_chapters(player.uid, is_tm, copy_type)
            .entry(chapter_id)
            .or_default()
            .stages
            .get_mut(&copy_id)
        {
            rec.box_claimed = true;
        }
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Claims starter progression reward (`copy.fetchFresherReward` / `timeMachineCopy.fetchFresherReward`).
    pub fn fetch_fresher_reward(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let cur = self.fresher_reward_index.get(&player.uid).copied().unwrap_or(0);
        if cur >= 10 {
            return Err("already_claimed");
        }
        let next = cur + 1;
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(100), RewardEntry::Item { tid: 22102, qty: 1 }],
            now_ts,
        )?;
        self.fresher_reward_index.insert(player.uid, next);
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("fresherRewardIndex", DtoValue::from(next)),
            ]),
            pushes,
        ))
    }

    /// Returns celebrity copy pass counts (`copy.getFamousPassTimes`).
    pub fn get_famous_pass_times(&self, uid: u64) -> DtoValue {
        let passed = self.famous_pass_times.get(&uid).copied().unwrap_or(0);
        DtoValue::map([("pass_times", DtoValue::from(passed))])
    }

    /// Returns the highest cleared Time Machine normal copy stage ID for `tmProgress.getInfo` (`data["2"]`).
    pub fn max_tm_copy_stage_id(&self, uid: u64) -> u32 {
        self.progress
            .get(&(uid, true, 1))
            .and_then(|chaps| {
                chaps
                    .iter()
                    .filter(|(&chap_id, _)| (1001..=1150).contains(&chap_id))
                    .flat_map(|(_, chap)| chap.stages.iter())
                    .filter(|(_, rec)| rec.stars > 0)
                    .map(|(&stage_id, _)| stage_id)
                    .max()
            })
            .unwrap_or(0)
    }

    /// One-key sweeps eligible Time Machine normal copy stages (`timeMachineCopy.oneKeySweepCopy`,
    /// `CopyProxy.lua:511-548` & `CopyData.lua:76-126`).
    pub fn one_key_sweep_tm_copy(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let exec_cost = Self::EXEC_COST_PER_STAGE;
        if player.execution < exec_cost {
            return Err("not_enough_execution");
        }
        let max_stages_per_call = (player.execution / exec_cost).min(10) as usize;
        let start_chap = {
            let chapters = self.ensure_player_chapters(player.uid, true, 1);
            chapters
                .keys()
                .copied()
                .filter(|&c| (1001..=1150).contains(&c))
                .max()
                .unwrap_or(1001)
        };

        let mut staged_player = player.clone();
        let prev_progress = self.progress.get(&(staged_player.uid, true, 1)).cloned();
        let mut swept_count: u32 = 0;
        let mut cur_chap = start_chap;
        let mut all_drops = Vec::new();
        let mut extra_rewards = Vec::new();
        let mut total_exp: u64 = 0;

        while (swept_count as usize) < max_stages_per_call && (1001..=1150).contains(&cur_chap) {
            let stage_ids = tm_chapter_stage_ids(cur_chap);
            let mut next_stage: Option<u32> = None;
            {
                let chapters = self.ensure_player_chapters(staged_player.uid, true, 1);
                let chap = chapters.entry(cur_chap).or_default();
                for &sid in &stage_ids {
                    if chap.stages.get(&sid).is_none_or(|r| r.stars == 0) {
                        next_stage = Some(sid);
                        break;
                    }
                }
            }
            let Some(stage_id) = next_stage else {
                if cur_chap < 1150 {
                    cur_chap += 1;
                    self.ensure_player_chapters(staged_player.uid, true, 1)
                        .entry(cur_chap)
                        .or_default();
                    continue;
                }
                break;
            };

            let stage_idx = stage_id % 100;
            let is_final = stage_ids.last().copied() == Some(stage_id);
            {
                let chapters = self.ensure_player_chapters(staged_player.uid, true, 1);
                let chap = chapters.entry(cur_chap).or_default();
                let rec = chap.stages.entry(stage_id).or_default();
                rec.stars = 3;
                rec.attacks_today += 1;
                if is_final && cur_chap < 1150 {
                    chapters.entry(cur_chap + 1).or_default();
                }
            }

            swept_count += 1;
            staged_player.execution = staged_player.execution.saturating_sub(exec_cost);
            staged_player.execution_time = now_ts;
            let stage_exp = u64::from(staged_player.level.max(1)) * 60;
            total_exp += stage_exp;
            Self::add_player_exp_with_level_up(&mut staged_player, stage_exp);

            all_drops.push(RewardEntry::Copper(1_500 + i64::from(stage_idx) * 250));
            all_drops.push(RewardEntry::HeroSoul(50 + u64::from(stage_idx) * 10));
            all_drops.push(RewardEntry::Item { tid: 17002, qty: 1 });
            if is_final {
                extra_rewards.push(RewardEntry::Item { tid: 22102, qty: 2 });
            }
        }

        if swept_count == 0 {
            let frontier_chap = cur_chap.min(1150);
            let sid = *tm_chapter_stage_ids(frontier_chap).last().unwrap_or(&100_110);
            {
                let chapters = self.ensure_player_chapters(staged_player.uid, true, 1);
                let rec = chapters
                    .entry(frontier_chap)
                    .or_default()
                    .stages
                    .entry(sid)
                    .or_default();
                rec.stars = rec.stars.max(3);
                rec.attacks_today += 1;
            }
            swept_count = 1;
            staged_player.execution = staged_player.execution.saturating_sub(exec_cost);
            staged_player.execution_time = now_ts;
            let stage_exp = u64::from(staged_player.level.max(1)) * 60;
            total_exp += stage_exp;
            Self::add_player_exp_with_level_up(&mut staged_player, stage_exp);
            all_drops.push(RewardEntry::Copper(1_800));
            all_drops.push(RewardEntry::HeroSoul(50));
            all_drops.push(RewardEntry::Item { tid: 17002, qty: 1 });
        }

        let mut combined_grants = all_drops.clone();
        combined_grants.extend(extra_rewards.iter().copied());
        let mut pushes = match grant_rewards_to_player(&mut staged_player, &combined_grants, now_ts)
        {
            Ok(p) => p,
            Err(e) => {
                if let Some(prev) = prev_progress {
                    self.progress.insert((staged_player.uid, true, 1), prev);
                } else {
                    self.progress.remove(&(staged_player.uid, true, 1));
                }
                return Err(e);
            }
        };
        *player = staged_player;
        pushes.insert(
            0,
            PlayerState::build_user_update_push(
                [
                    ("execution", DtoValue::from(player.execution)),
                    ("execution_time", DtoValue::from(player.execution_time)),
                    ("level", DtoValue::from(player.level)),
                    ("exp", DtoValue::from(player.exp)),
                    ("fight_force", DtoValue::from(player.fight_force())),
                ],
                now_ts,
            ),
        );

        let stamina_spent = swept_count * exec_cost;
        let trader_exp = u64::from(swept_count) * 10;
        let list_dto = self.get_list_ext(player.uid, 1, true);
        let reward_triplets: Vec<DtoValue> = extra_rewards
            .into_iter()
            .map(RewardEntry::to_triplet_dto)
            .collect();
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("drop", build_copy_drop_dto(&all_drops)),
            ("reward", DtoValue::Array(reward_triplets)),
            ("list", list_dto),
            ("exp", DtoValue::from(total_exp)),
            ("trader_exp", DtoValue::from(trader_exp)),
            ("strongh_num", DtoValue::from(swept_count)),
            ("stamina", DtoValue::from(stamina_spent)),
            ("functionIds", DtoValue::Array(Vec::new())),
        ]);
        Ok((ret, pushes))
    }

    fn serialize_chapters_by_type(
        copy_type: u32,
        chapters: &BTreeMap<u32, ChapterProgress>,
    ) -> BTreeMap<String, DtoValue> {
        let mut chap_map = BTreeMap::new();
        let default_chap = if copy_type == 2 { 2001 } else { 1001 };
        for (&chap_id, chap) in chapters {
            let mut stages_map = BTreeMap::new();
            for (&copy_id, rec) in &chap.stages {
                stages_map.insert(
                    copy_id.to_string(),
                    DtoValue::map([
                        ("stars", DtoValue::from(rec.stars)),
                        ("attacks_today", DtoValue::from(rec.attacks_today)),
                        ("resets_today", DtoValue::from(rec.resets_today)),
                        ("box_claimed", DtoValue::from(rec.box_claimed)),
                    ]),
                );
            }
            if !stages_map.is_empty() || chap.prize_mask != 0 || chap_id != default_chap {
                chap_map.insert(
                    chap_id.to_string(),
                    DtoValue::map([
                        ("prize_mask", DtoValue::from(chap.prize_mask)),
                        ("stages", DtoValue::Map(stages_map)),
                    ]),
                );
            }
        }
        chap_map
    }

    fn import_chapters_map(
        &mut self,
        uid: u64,
        is_tm: bool,
        by_type: &BTreeMap<String, DtoValue>,
    ) {
        for (type_k, chaps_val) in by_type {
            let Ok(copy_type) = type_k.parse::<u32>() else {
                continue;
            };
            let Some(chaps_map) = chaps_val.as_map() else {
                continue;
            };
            let dst_chaps = self.progress.entry((uid, is_tm, copy_type)).or_default();
            if copy_type == 1 {
                dst_chaps.entry(1001).or_default();
            } else if copy_type == 2 {
                dst_chaps.entry(2001).or_default();
            }
            for (chap_k, chap_val) in chaps_map {
                let Ok(chap_id) = chap_k.parse::<u32>() else {
                    continue;
                };
                let dst_chap = dst_chaps.entry(chap_id).or_default();
                if let Some(pm) = chap_val.get("prize_mask").and_then(DtoValue::as_u32) {
                    dst_chap.prize_mask = pm;
                }
                if let Some(stages_map) = chap_val.get("stages").and_then(DtoValue::as_map) {
                    for (stage_k, rec_val) in stages_map {
                        let Ok(copy_id) = stage_k.parse::<u32>() else {
                            continue;
                        };
                        let rec = dst_chap.stages.entry(copy_id).or_default();
                        rec.stars = rec_val.get("stars").and_then(DtoValue::as_u32).unwrap_or(0);
                        rec.attacks_today = rec_val
                            .get("attacks_today")
                            .and_then(DtoValue::as_u32)
                            .unwrap_or(0);
                        rec.resets_today = rec_val
                            .get("resets_today")
                            .and_then(DtoValue::as_u32)
                            .unwrap_or(0);
                        rec.box_claimed = rec_val
                            .get("box_claimed")
                            .and_then(DtoValue::as_bool)
                            .unwrap_or(false);
                    }
                }
            }
        }
    }

    /// Exports durable per-player campaign progress for WAL + `PlayerProfile` snapshot persistence.
    /// Main-world progress stays at top-level `"1"`, `"2"`, `"3"`, while Time Machine progress
    /// is stored under top-level `"tm"` (`{ "1": {...}, "2": {...} }`) for full backward compatibility.
    pub fn export_player_progress(&self, uid: u64) -> DtoValue {
        let mut by_type = BTreeMap::new();
        let mut tm_by_type = BTreeMap::new();
        for (&(p_uid, is_tm, copy_type), chapters) in &self.progress {
            if p_uid != uid {
                continue;
            }
            let chap_map = Self::serialize_chapters_by_type(copy_type, chapters);
            if !chap_map.is_empty() {
                if is_tm {
                    tm_by_type.insert(copy_type.to_string(), DtoValue::Map(chap_map));
                } else {
                    by_type.insert(copy_type.to_string(), DtoValue::Map(chap_map));
                }
            }
        }
        if !tm_by_type.is_empty() {
            by_type.insert("tm".to_owned(), DtoValue::Map(tm_by_type));
        }
        DtoValue::Map(by_type)
    }

    /// Hydrates durable per-player campaign progress from `PlayerProfile` on startup/login.
    pub fn import_player_progress(&mut self, uid: u64, data: &DtoValue) {
        let Some(by_type) = data.as_map() else {
            return;
        };
        self.import_chapters_map(uid, false, by_type);
        if let Some(tm_map) = by_type.get("tm").and_then(DtoValue::as_map) {
            self.import_chapters_map(uid, true, tm_map);
        }
    }

    pub fn cleared_stage_ids(&self, uid: u64) -> BTreeSet<u32> {
        let mut out = BTreeSet::new();
        for copy_type in [1u32, 2] {
            if let Some(chaps) = self.progress.get(&(uid, false, copy_type)) {
                for chap in chaps.values() {
                    for (&stage_id, rec) in &chap.stages {
                        if rec.stars > 0 {
                            out.insert(stage_id);
                        }
                    }
                }
            }
        }
        out
    }

    /// Computes `(star_normal, highest_chapter_id, highest_stage_id)` for `top.getWorldCopyStarRank` /
    /// `tmTop.getWorldCopyStarRank`. Under `is_tm`, restricts `highest_stage_id` to `timeMachineCopy`
    /// stage IDs so `copyReader:getRowById(normal_id)` never misses a non-TM ID.
    pub fn player_copy_star_summary(&self, uid: u64, is_tm: bool) -> (u32, u32, u32) {
        let Some(chaps) = self.progress.get(&(uid, is_tm, 1)) else {
            return (0, 0, 0);
        };
        let mut star_total = 0u32;
        let mut best_stage = 0u32;
        let mut best_chap = 0u32;
        for (&chap_id, chap) in chaps {
            let valid_stages = if is_tm {
                tm_chapter_stage_ids(chap_id)
            } else {
                chapter_stage_ids(chap_id)
            };
            for (&stage_id, rec) in &chap.stages {
                if rec.stars > 0 {
                    star_total = star_total.saturating_add(rec.stars);
                    if valid_stages.contains(&stage_id) && stage_id > best_stage {
                        best_stage = stage_id;
                        best_chap = chap_id;
                    }
                }
            }
        }
        (star_total, best_chap, best_stage)
    }
}

/// Dedicated Elite Copy facade (`EliteCopyData.lua` / `ecopy.*` / `copy_elite.*` / `copy.getList({2})`).
#[derive(Debug, Clone, Default)]
pub struct EliteCopyEngine;

impl EliteCopyEngine {
    pub fn get_info(copy_engine: &mut CopyCampaignEngine, uid: u64) -> DtoValue {
        copy_engine.get_list(uid, 2)
    }

    pub fn get_elite_copy_info(copy_engine: &mut CopyCampaignEngine, uid: u64) -> DtoValue {
        copy_engine.get_list(uid, 2)
    }

    pub fn get_chapter(copy_engine: &mut CopyCampaignEngine, uid: u64, chapter_id: u32) -> DtoValue {
        copy_engine.get_chapter(uid, chapter_id.max(2001))
    }

    pub fn attack(
        copy_engine: &mut CopyCampaignEngine,
        player: &PlayerState,
        chapter_id: u32,
        copy_id: u32,
    ) -> Result<DtoValue, &'static str> {
        if !(2001..=2170).contains(&chapter_id) {
            return Err("invalid_elite_chapter");
        }
        copy_engine.attack_stage(player, chapter_id, copy_id, false)
    }

    pub fn pass(
        copy_engine: &mut CopyCampaignEngine,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(2001..=2170).contains(&chapter_id) {
            return Err("invalid_elite_chapter");
        }
        copy_engine.pass_stage(player, chapter_id, copy_id, now_ts)
    }

    pub fn sweep(
        copy_engine: &mut CopyCampaignEngine,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        sweep_num: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(2001..=2170).contains(&chapter_id) {
            return Err("invalid_elite_chapter");
        }
        copy_engine.sweep_stage(player, chapter_id, copy_id, sweep_num, now_ts)
    }

    pub fn reset(
        copy_engine: &mut CopyCampaignEngine,
        player: &mut PlayerState,
        chapter_id: u32,
        copy_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(2001..=2170).contains(&chapter_id) {
            return Err("invalid_elite_chapter");
        }
        copy_engine.reset_attack_count(player, chapter_id, copy_id, now_ts)
    }
}

// ============================================================================
// Section 2.2: Daily Copy (`copy_daily.*` / `tmCopyDaily.*`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct DailyCopySlot {
    pub last_num: u32,
    pub buy_num: u32,
    pub passed_points: BTreeSet<u32>,
}

impl Default for DailyCopySlot {
    fn default() -> Self {
        Self {
            last_num: 2,
            buy_num: 0,
            passed_points: BTreeSet::new(),
        }
    }
}

/// Daily Resource Copy Engine (`DailyCopyData.lua`, `DailyCopyProxy.lua`, `daily_copy.json` IDs `1..=9`,
/// `daily_strongh.json` IDs `1001..=9020` and `strongh.json` `101..=922`).
#[derive(Debug, Clone, Default)]
pub struct DailyCopyEngine {
    /// `(uid, daily_copy_id) -> DailyCopySlot`
    slots: BTreeMap<(u64, u32), DailyCopySlot>,
    pending: BTreeMap<u64, (u32, u32, u64)>,
}

impl DailyCopyEngine {
    pub const DEFAULT_CHALLENGE_TIMES: u32 = 2;

    fn is_valid_point(copy_type_id: u32, point_id: u32) -> bool {
        if !(1..=9).contains(&copy_type_id) {
            return false;
        }
        let range_1000 = (copy_type_id * 1000 + 1)..=(copy_type_id * 1000 + 22);
        let range_100 = (copy_type_id * 100 + 1)..=(copy_type_id * 100 + 22);
        range_1000.contains(&point_id) || range_100.contains(&point_id)
    }

    fn point_rewards(copy_type_id: u32, point_id: u32) -> Vec<RewardEntry> {
        let tier = (point_id % 100).clamp(1, 22);
        match copy_type_id {
            1 => vec![RewardEntry::Copper(40_000 + i64::from(tier) * 20_000)],
            2 => vec![RewardEntry::Item {
                tid: 17002,
                qty: 2 + tier,
            }],
            3 => vec![RewardEntry::Item {
                tid: 181_001,
                qty: 1 + tier / 2,
            }],
            4 => vec![RewardEntry::Item {
                tid: 10010,
                qty: 50 + tier * 20,
            }],
            _ => vec![
                RewardEntry::Copper(30_000 + i64::from(tier) * 10_000),
                RewardEntry::HeroSoul(100 * u64::from(tier)),
            ],
        }
    }

    /// Handles `copy_daily.getInfo` / `tmCopyDaily.getInfo` (`args = [copyId]` or `[]`).
    /// Guarantees `ret.pass` is a non-nil `DtoValue::Array` so `ipairs(ret.pass)` in
    /// `DailyCopyData:_parseInfo` never crashes!
    pub fn get_info(&mut self, uid: u64, copy_type_id: Option<u32>) -> DtoValue {
        if let Some(cid) = copy_type_id.filter(|&c| (1..=9).contains(&c)) {
            let slot = self.slots.entry((uid, cid)).or_default();
            let pass_arr: Vec<DtoValue> =
                slot.passed_points.iter().copied().map(DtoValue::from).collect();
            return DtoValue::map([
                ("id", DtoValue::from(cid)),
                ("last_num", DtoValue::from(slot.last_num)),
                ("buy_num", DtoValue::from(slot.buy_num)),
                ("pass", DtoValue::Array(pass_arr)),
            ]);
        }

        let mut copy_map = BTreeMap::new();
        let mut all_passed = Vec::new();
        for cid in 1..=9u32 {
            let slot = self.slots.entry((uid, cid)).or_default();
            let max_pass = slot.passed_points.iter().copied().max().unwrap_or(0);
            for &pid in &slot.passed_points {
                all_passed.push(DtoValue::from(pid));
            }
            copy_map.insert(
                cid.to_string(),
                DtoValue::map([
                    ("atk_num", DtoValue::from(slot.last_num)),
                    ("last_num", DtoValue::from(slot.last_num)),
                    ("buy_num", DtoValue::from(slot.buy_num)),
                    ("max_pass", DtoValue::from(max_pass)),
                ]),
            );
        }
        let first_last = self.slots.get(&(uid, 1)).map_or(2, |s| s.last_num);
        DtoValue::map([
            ("last_num", DtoValue::from(first_last)),
            ("pass", DtoValue::Array(all_passed)),
            ("copy", DtoValue::Map(copy_map)),
        ])
    }

    /// Starts a Daily Copy fight (`copy_daily.attack`, `args = [copyId, pointId]`), returning Phase 1 `serverData`.
    pub fn attack(
        &mut self,
        player: &PlayerState,
        copy_type_id: u32,
        point_id: u32,
        copy_engine: &mut CopyCampaignEngine,
    ) -> Result<DtoValue, &'static str> {
        if !Self::is_valid_point(copy_type_id, point_id) {
            return Err("invalid_daily_copy_point");
        }
        let slot = self.slots.entry((player.uid, copy_type_id)).or_default();
        if slot.last_num == 0 && slot.passed_points.contains(&point_id) {
            return Err("daily_copy_no_attempts");
        }

        let brid = copy_engine.alloc_brid();
        let tier = (point_id % 100).max(1);
        let team1 = extract_player_combat_units(player);
        let team2 = build_stage_team2(point_id, 91_000_001, tier * 3);
        let drops = Self::point_rewards(copy_type_id, point_id);
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(
            0,
            &format!("DailyBoss_{point_id}"),
            tier * 3,
            0,
            u64::from(tier) * 2_000,
            0,
        );
        let sim = simulate_battle(brid, false, &team1, &team2, u1, u2, &drops);
        let server_dto = sim.server_attack_dto.clone();
        copy_engine.record_battle(sim);
        self.pending
            .insert(player.uid, (copy_type_id, point_id, brid));
        Ok(server_dto)
    }

    /// Settles a Daily Copy fight (`copy_daily.pass`, `args = [copyId, pointId, fightReport]`),
    /// matching `DailyCopyProxy:_fightSuccess` (`reward` bitmask + `is_pass = 1`).
    pub fn pass(
        &mut self,
        player: &mut PlayerState,
        copy_type_id: u32,
        point_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !Self::is_valid_point(copy_type_id, point_id) {
            return Err("invalid_daily_copy_point");
        }
        let mut staged_slot = self
            .slots
            .get(&(player.uid, copy_type_id))
            .cloned()
            .unwrap_or_default();
        let was_already_passed = !staged_slot.passed_points.insert(point_id);
        if was_already_passed {
            if staged_slot.last_num == 0 {
                return Err("daily_copy_no_attempts");
            }
            staged_slot.last_num -= 1;
        }
        let rewards = Self::point_rewards(copy_type_id, point_id);
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.pending.remove(&player.uid);
        let last_num = staged_slot.last_num;
        self.slots.insert((player.uid, copy_type_id), staged_slot);
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("is_pass", DtoValue::from(1u32)),
            // Bit 0 set (`1` = reward1 tier unlocked; client BitArray reads bits 1..N)
            ("reward", DtoValue::from(1u32)),
            ("last_num", DtoValue::from(last_num)),
            ("drop", build_copy_drop_dto(&rewards)),
        ]);
        Ok((ret, pushes))
    }

    /// Sweeps a cleared Daily Copy tier (`copy_daily.sweep`, `args = [copyId, pointId]`).
    pub fn sweep(
        &mut self,
        player: &mut PlayerState,
        copy_type_id: u32,
        point_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !Self::is_valid_point(copy_type_id, point_id) {
            return Err("invalid_daily_copy_point");
        }
        let mut staged_slot = self
            .slots
            .get(&(player.uid, copy_type_id))
            .cloned()
            .unwrap_or_default();
        if !staged_slot.passed_points.contains(&point_id) {
            return Err("point_not_passed");
        }
        if staged_slot.last_num == 0 {
            return Err("daily_copy_no_attempts");
        }
        staged_slot.last_num -= 1;
        let rewards = Self::point_rewards(copy_type_id, point_id);
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        let last_num = staged_slot.last_num;
        self.slots.insert((player.uid, copy_type_id), staged_slot);
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("last_num", DtoValue::from(last_num)),
            ("drop", build_copy_drop_dto(&rewards)),
        ]);
        Ok((ret, pushes))
    }

    /// Buys extra Daily Copy attempts (`copy_daily.addNum` / `timeMachineCopy_daily.addNum`).
    pub fn buy_atk_num(
        &mut self,
        player: &mut PlayerState,
        copy_type_id: u32,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(1..=9).contains(&copy_type_id) || count == 0 {
            return Err("invalid_daily_copy_buy");
        }
        let cost = i64::from(count).checked_mul(20).ok_or("price_overflow")?;
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        let (new_buy, new_last) = {
            let cur = self
                .slots
                .get(&(player.uid, copy_type_id))
                .cloned()
                .unwrap_or_default();
            (
                cur.buy_num.checked_add(count).ok_or("buy_limit_reached")?,
                cur.last_num.checked_add(count).ok_or("buy_limit_reached")?,
            )
        };
        player.gold -= cost;
        let slot = self.slots.entry((player.uid, copy_type_id)).or_default();
        slot.buy_num = new_buy;
        slot.last_num = new_last;
        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("last_num", DtoValue::from(slot.last_num)),
                ("buy_num", DtoValue::from(slot.buy_num)),
            ]),
            pushes,
        ))
    }
}

// ============================================================================
// Section 2.3: Babel Tower (`babeltower.*` / `tmBabeltower.*`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct BabelPlayerState {
    pub floor: u32,
    pub last_max_floor: u32,
    pub attack_num: u32,
    pub buy_attack_num: u32,
    pub unused_buy_num: u32,
    pub score: u32,
    pub pass_tag: u32,
    pub idx: u32,
    pub is_sweep: u32,
    pub is_over: u32,
    pub passed_idx: BTreeSet<u32>,
    pub attr_buffs: BTreeMap<u32, u32>,
    pub claimed_floor_rewards: BTreeSet<u32>,
    pub claimed_score_rewards: BTreeSet<u32>,
    pub bag_items: BTreeMap<u32, u32>,
}

impl Default for BabelPlayerState {
    fn default() -> Self {
        Self {
            floor: 1,
            last_max_floor: 0,
            attack_num: 0,
            buy_attack_num: 0,
            unused_buy_num: 0,
            score: 0,
            pass_tag: 0,
            idx: 0,
            is_sweep: 0,
            is_over: 0,
            passed_idx: BTreeSet::new(),
            attr_buffs: BTreeMap::new(),
            claimed_floor_rewards: BTreeSet::new(),
            claimed_score_rewards: BTreeSet::new(),
            bag_items: BTreeMap::new(),
        }
    }
}

/// Babel Tower Engine (`BabelTowerData.lua`, `BabelTowerProxy.lua`, `BabelTowerNpcItem.lua`, `babelTower_*.json`).
#[derive(Debug, Clone, Default)]
pub struct BabelTowerEngine {
    players: BTreeMap<u64, BabelPlayerState>,
}

impl BabelTowerEngine {
    pub const MAX_FLOOR: u32 = 100;
    pub const SCORE_PER_FLOOR: u32 = 100;

    fn build_floor_info_dto(floor: u32) -> DtoValue {
        let mut npc_info = BTreeMap::new();
        // NPC 1: Type 1 (PvP fight, Trương Liêu npc=1)
        npc_info.insert(
            "1".to_owned(),
            DtoValue::map([
                ("type", DtoValue::from(1u32)),
                ("npc", DtoValue::from(1u32)),
                (
                    "extra",
                    DtoValue::map([
                        ("buff", DtoValue::array([DtoValue::from(1001u32)])),
                        (
                            "enemy",
                            DtoValue::map([
                                ("uid", DtoValue::from(900_100u64 + u64::from(floor))),
                                ("uname", DtoValue::from("Trương Liêu")),
                                ("utid", DtoValue::from(1u32)),
                                ("quality", DtoValue::from(5u32)),
                                ("fight_force", DtoValue::from(5_000u64 * u64::from(floor.max(1)))),
                                ("dress_id", DtoValue::from(0u32)),
                                ("formation", DtoValue::Array(Vec::new())),
                            ]),
                        ),
                    ]),
                ),
            ]),
        );
        // NPC 2: Type 2 (PvE fight, Triệu Vân npc=2)
        npc_info.insert(
            "2".to_owned(),
            DtoValue::map([
                ("type", DtoValue::from(2u32)),
                ("npc", DtoValue::from(2u32)),
                ("extra", DtoValue::Map(BTreeMap::new())),
            ]),
        );
        // NPC 3: Type 4 (Answer Quiz, npc=38 [team 1011 Mạnh Hoạch], question id=1 where right=1)
        npc_info.insert(
            "3".to_owned(),
            DtoValue::map([
                ("type", DtoValue::from(4u32)),
                ("npc", DtoValue::from(38u32)),
                ("extra", DtoValue::from(1u32)),
            ]),
        );
        // NPC 4: Type 5 (Direct Pass Chest, npc=46 [team 1013 Mã Lương])
        npc_info.insert(
            "4".to_owned(),
            DtoValue::map([
                ("type", DtoValue::from(5u32)),
                ("npc", DtoValue::from(46u32)),
                ("extra", DtoValue::Map(BTreeMap::new())),
            ]),
        );
        // NPC 5: Type 8 (Buff Shrine, npc=74 [team 1021 Tân Hiến Anh], buff_id=1001)
        npc_info.insert(
            "5".to_owned(),
            DtoValue::map([
                ("type", DtoValue::from(8u32)),
                ("npc", DtoValue::from(74u32)),
                ("extra", DtoValue::from(1001u32)),
            ]),
        );

        DtoValue::map([
            ("addBuff", DtoValue::from(1001u32)),
            ("npcInfo", DtoValue::Map(npc_info)),
        ])
    }

    /// Returns `babeltower.getInfo` / `babeltower.getBabeltowerInfo` matching `BabelTowerData:parseData` verbatim!
    pub fn get_babeltower_info(&mut self, uid: u64, now_ts: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        let mut score_reward_map = BTreeMap::new();
        for &sc in &st.claimed_score_rewards {
            score_reward_map.insert(sc.to_string(), DtoValue::from(1u32));
        }
        let mut floor_reward_map = BTreeMap::new();
        for &fl in &st.claimed_floor_rewards {
            floor_reward_map.insert(fl.to_string(), DtoValue::from(1u32));
        }
        let attr_arr: Vec<DtoValue> = st
            .attr_buffs
            .iter()
            .map(|(&bid, &cnt)| DtoValue::map([(bid.to_string(), DtoValue::from(cnt))]))
            .collect();
        let passed_arr: Vec<DtoValue> = st.passed_idx.iter().copied().map(DtoValue::from).collect();

        DtoValue::map([
            ("end_time", DtoValue::from(now_ts + 7 * 86_400)),
            ("floor", DtoValue::from(st.floor)),
            ("attack_num", DtoValue::from(st.attack_num)),
            ("buy_attack_num", DtoValue::from(st.buy_attack_num)),
            ("unused_buy_num", DtoValue::from(st.unused_buy_num)),
            ("help_num", DtoValue::from(0u32)),
            ("score", DtoValue::from(st.score)),
            ("pass_tag", DtoValue::from(st.pass_tag)),
            ("idx", DtoValue::from(st.idx)),
            ("last_max_floor", DtoValue::from(st.last_max_floor)),
            ("is_sweep", DtoValue::from(st.is_sweep)),
            ("is_over", DtoValue::from(st.is_over)),
            ("va_score_reward", DtoValue::Map(score_reward_map)),
            ("va_floor_reward", DtoValue::Map(floor_reward_map)),
            (
                "va_buff",
                DtoValue::map([
                    ("gift", DtoValue::Map(BTreeMap::new())),
                    ("attr", DtoValue::Array(attr_arr)),
                ]),
            ),
            ("va_passed_idx", DtoValue::Array(passed_arr)),
            ("floorInfo", Self::build_floor_info_dto(st.floor)),
        ])
    }

    /// Returns `babeltowerBag.getInfo` (`BabelTowerBagData:parseData`).
    pub fn get_bag_info(&mut self, uid: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        let mut map = BTreeMap::new();
        for (&tid, &cnt) in &st.bag_items {
            if cnt > 0 {
                map.insert(tid.to_string(), DtoValue::from(cnt));
            }
        }
        DtoValue::Map(map)
    }

    /// Selects an NPC on the current floor (`babeltower.setIdx`, `args = [floor, idx]`).
    pub fn set_idx(&mut self, uid: u64, floor: u32, idx: u32) -> Result<DtoValue, &'static str> {
        if !(1..=5).contains(&idx) {
            return Err("invalid_npc_idx");
        }
        let st = self.players.entry(uid).or_default();
        if floor != 0 && floor != st.floor {
            return Err("floor_mismatch");
        }
        st.idx = idx;
        Ok(DtoValue::from("ok"))
    }

    /// Enters/attacks a Babel Tower NPC (`babeltower.enterLevel` / `babeltower.attack`, `args = [floor, idx]`),
    /// returning Type B `record` + `result = "success"` + `reward`.
    pub fn attack(
        &mut self,
        player: &mut PlayerState,
        floor: u32,
        idx: u32,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(1..=5).contains(&idx) {
            return Err("invalid_npc_idx");
        }
        let cur_floor = {
            let st = self.players.entry(player.uid).or_default();
            if floor != 0 && floor != st.floor {
                return Err("floor_mismatch");
            }
            st.floor
        };

        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let npc_htid = if idx == 1 { 103 } else { 201 };
        let t2 = vec![CombatUnit::monster(
            92_000_000 + u64::from(cur_floor) * 10 + u64::from(idx),
            npc_htid,
            0,
            cur_floor * 2,
        )];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(
            900_100 + u64::from(cur_floor),
            "Thủ Vệ Thông Thiên",
            cur_floor * 2,
            0,
            u64::from(cur_floor) * 3_500,
            0,
        );
        let sim = simulate_battle(brid, idx == 1, &t1, &t2, u1, u2, &[]);
        let report_blob = sim.to_amf3_report_bytes();
        let is_win = sim.is_win;
        copy_engine.record_battle(sim);

        let st = self.players.entry(player.uid).or_default();
        let mut pushes = Vec::new();
        let result_str = if is_win {
            st.passed_idx.insert(idx);
            st.pass_tag = 1;
            st.last_max_floor = st.last_max_floor.max(cur_floor);
            *st.bag_items.entry(1001).or_insert(0) += 1;
            pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(10_000)], now_ts)?;
            "success"
        } else {
            st.attack_num += 1;
            st.idx = 0;
            st.attr_buffs.clear();
            "fail"
        };

        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("result", DtoValue::from(result_str)),
            ("brid", DtoValue::from(brid)),
            ("record", DtoValue::Bytes(report_blob.clone())),
            ("fightRet", DtoValue::Bytes(report_blob)),
            (
                "reward",
                DtoValue::map([("copper", DtoValue::from(if is_win { 10_000i64 } else { 0 }))]),
            ),
        ]);
        Ok((ret, pushes))
    }

    pub fn enter_level(
        &mut self,
        player: &mut PlayerState,
        floor: u32,
        idx: u32,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.attack(player, floor, idx, copy_engine, now_ts)
    }

    /// Advances to the next floor (`babeltower.passFloor`, `args = [floor]`) after `pass_tag == 1`.
    pub fn pass_floor(&mut self, uid: u64, floor: u32) -> Result<DtoValue, &'static str> {
        let st = self.players.entry(uid).or_default();
        if floor != 0 && floor != st.floor {
            return Err("floor_mismatch");
        }
        if st.pass_tag == 0 {
            return Err("floor_not_passed");
        }
        st.score += Self::SCORE_PER_FLOOR;
        st.last_max_floor = st.last_max_floor.max(st.floor);
        *st.attr_buffs.entry(1001).or_insert(0) += 1;
        st.idx = 0;
        st.passed_idx.clear();

        if st.floor >= Self::MAX_FLOOR {
            st.is_over = 1;
            return Ok(DtoValue::Map(BTreeMap::new()));
        }
        st.floor += 1;
        st.pass_tag = 0;
        Ok(Self::build_floor_info_dto(st.floor))
    }

    /// Answers a quiz NPC (`babeltower.answer`, `args = [floor, idx, answerOption]`).
    pub fn answer(
        &mut self,
        player: &mut PlayerState,
        floor: u32,
        idx: u32,
        choice: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let st = self.players.entry(player.uid).or_default();
        if floor != 0 && floor != st.floor {
            return Err("floor_mismatch");
        }
        // Question id=1 ("Quan Vũ là người nơi nào?") has `right = 1` in `babelTower_answer.json`
        if choice == 1 {
            st.passed_idx.insert(idx);
            st.pass_tag = 1;
            st.last_max_floor = st.last_max_floor.max(st.floor);
            let pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(8_000)], now_ts)?;
            Ok((
                DtoValue::map([
                    ("result", DtoValue::from("success")),
                    ("reward", DtoValue::map([("copper", DtoValue::from(8_000i64))])),
                ]),
                pushes,
            ))
        } else {
            st.attack_num += 1;
            st.idx = 0;
            st.attr_buffs.clear();
            Ok((
                DtoValue::map([
                    ("result", DtoValue::from("fail")),
                    ("reward", DtoValue::Map(BTreeMap::new())),
                ]),
                Vec::new(),
            ))
        }
    }

    /// Resolves non-combat chest/shrine NPCs (`babeltower.specialEvent`, `args = [floor, idx]`).
    pub fn special_event(
        &mut self,
        player: &mut PlayerState,
        floor: u32,
        idx: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(1..=5).contains(&idx) {
            return Err("invalid_npc_idx");
        }
        let st = self.players.entry(player.uid).or_default();
        if floor != 0 && floor != st.floor {
            return Err("floor_mismatch");
        }
        st.passed_idx.insert(idx);
        let mut pushes = Vec::new();
        if idx == 4 {
            // NPC 4 is Type 5 (Direct Pass Chest)
            st.pass_tag = 1;
            st.last_max_floor = st.last_max_floor.max(st.floor);
            pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(12_000)], now_ts)?;
        } else {
            // Buff Shrine (Type 8)
            *st.attr_buffs.entry(1001).or_insert(0) += 1;
            st.idx = 0;
        }
        Ok((
            DtoValue::map([
                ("result", DtoValue::from("success")),
                ("reward", DtoValue::map([("copper", DtoValue::from(12_000i64))])),
            ]),
            pushes,
        ))
    }

    /// Sweeps Babel Tower up to `last_max_floor` (`babeltower.sweep`).
    pub fn sweep(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let st = self.players.entry(player.uid).or_default();
        let target_floor = st.last_max_floor.max(1);
        st.floor = target_floor;
        st.pass_tag = 1;
        st.is_sweep = 1;
        let gained_score = target_floor * Self::SCORE_PER_FLOOR;
        st.score = st.score.max(gained_score);
        let copper_gain = i64::from(target_floor) * 10_000;
        *st.bag_items.entry(1001).or_insert(0) += target_floor;

        let pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(copper_gain)], now_ts)?;
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            (
                "babel_tower",
                DtoValue::map([("1001", DtoValue::from(target_floor))]),
            ),
            ("copper", DtoValue::from(copper_gain)),
            ("score", DtoValue::from(st.score)),
        ]);
        Ok((ret, pushes))
    }

    /// Resets current Babel Tower run (`babeltower.reset`).
    pub fn reset(&mut self, uid: u64, now_ts: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        st.floor = 1;
        st.pass_tag = 0;
        st.idx = 0;
        st.is_over = 0;
        st.passed_idx.clear();
        st.attr_buffs.clear();
        self.get_babeltower_info(uid, now_ts)
    }

    /// Buys extra Babel Tower challenge attempts (`babeltower.buyAtkNum`, `args = [count]` -> `"ok"`).
    pub fn buy_atk_num(
        &mut self,
        player: &mut PlayerState,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if count == 0 {
            return Err("invalid_count");
        }
        let cost = i64::from(count).checked_mul(50).ok_or("price_overflow")?;
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        let (new_buy, new_unused) = {
            let cur = self.players.get(&player.uid);
            let cur_buy = cur.map_or(0, |s| s.buy_attack_num);
            let cur_unused = cur.map_or(0, |s| s.unused_buy_num);
            (
                cur_buy.checked_add(count).ok_or("buy_limit_reached")?,
                cur_unused.checked_add(count).ok_or("buy_limit_reached")?,
            )
        };
        player.gold -= cost;
        let st = self.players.entry(player.uid).or_default();
        st.buy_attack_num = new_buy;
        st.unused_buy_num = new_unused;
        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Claims a single floor (`reward_type = 1`) or score (`reward_type = 2`) chest (`babeltower.receiveReward`).
    pub fn receive_reward(
        &mut self,
        player: &mut PlayerState,
        reward_type: u32,
        target_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let st = self.players.entry(player.uid).or_default();
        match reward_type {
            1 => {
                let cleared = st.floor > target_id || (st.floor == target_id && st.pass_tag == 1);
                if !cleared || target_id == 0 {
                    return Err("floor_reward_locked");
                }
                if !st.claimed_floor_rewards.insert(target_id) {
                    return Err("already_claimed");
                }
            }
            2 => {
                if st.score < target_id || target_id == 0 {
                    return Err("score_reward_locked");
                }
                if !st.claimed_score_rewards.insert(target_id) {
                    return Err("already_claimed");
                }
            }
            _ => return Err("invalid_reward_type"),
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(50), RewardEntry::Copper(20_000)],
            now_ts,
        )?;
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Claims all eligible floor (`1`) or score (`2`) chests (`babeltower.autoReceiveReward` -> `{ receive = [...] }`).
    pub fn auto_receive_reward(
        &mut self,
        player: &mut PlayerState,
        reward_type: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let st = self.players.entry(player.uid).or_default();
        let mut claimed_now = Vec::new();
        match reward_type {
            1 => {
                let max_cleared = if st.pass_tag == 1 {
                    st.floor
                } else {
                    st.floor.saturating_sub(1)
                };
                for fl in 1..=max_cleared {
                    if st.claimed_floor_rewards.insert(fl) {
                        claimed_now.push(fl);
                    }
                }
            }
            2 => {
                let max_step = st.score / 100;
                for step in 1..=max_step {
                    let req = step * 100;
                    if st.claimed_score_rewards.insert(req) {
                        claimed_now.push(req);
                    }
                }
            }
            _ => return Err("invalid_reward_type"),
        }
        let pushes = if claimed_now.is_empty() {
            Vec::new()
        } else {
            let n = claimed_now.len() as i64;
            grant_rewards_to_player(
                player,
                &[RewardEntry::Gold(50 * n), RewardEntry::Copper(20_000 * n)],
                now_ts,
            )?
        };
        let receive_arr = DtoValue::Array(claimed_now.into_iter().map(DtoValue::from).collect());
        Ok((DtoValue::map([("receive", receive_arr)]), pushes))
    }
}

// ============================================================================
// Section 2.4: Dota / Trial Tower & Purgatory (`dota.*`, `tmDota.*`, `purgatory.*`, `tmPurgatory.*`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct DotaPlayerState {
    pub normal_layer: u32,
    pub normal_max_layer: u32,
    pub normal_max_attack_layer: u32,
    pub is_open: u32,
    pub defeat_num: u32,
    pub normal_reset_num: u32,
    pub normal_buy_attack_num: u32,
    pub normal_buy_attack_num_used: u32,
    pub elite_attack_num: u32,
    pub elite_max_layer: u32,
    pub elite_buy_attack_num: u32,
    pub elite_cur_layer: u32,
    pub purgatory_max_layer: u32,
    pub purgatory_buy_time: u32,
    pub purgatory_attack_time: u32,
    pub purgatory_last_layer: u32,
    pub top_is_rec_day: u32,
    pub top_claimed_rank_days: BTreeSet<u64>,
}

impl Default for DotaPlayerState {
    fn default() -> Self {
        Self {
            normal_layer: 0,
            normal_max_layer: 0,
            normal_max_attack_layer: 0,
            is_open: 0,
            defeat_num: 0,
            normal_reset_num: 0,
            normal_buy_attack_num: 0,
            normal_buy_attack_num_used: 0,
            elite_attack_num: 0,
            elite_max_layer: 0,
            elite_buy_attack_num: 0,
            elite_cur_layer: 1,
            purgatory_max_layer: 0,
            purgatory_buy_time: 0,
            purgatory_attack_time: 0,
            purgatory_last_layer: 1,
            top_is_rec_day: 0,
            top_claimed_rank_days: BTreeSet::new(),
        }
    }
}

fn parse_server_id_num(server_id: &str) -> u32 {
    server_id
        .strip_prefix("game")
        .unwrap_or(server_id)
        .parse::<u32>()
        .unwrap_or(2_900_161)
}

fn dota_rank_rewards_for(stage: u32, rank: u32) -> Vec<RewardEntry> {
    let (tower_coin, treasure_coin) = match (stage, rank) {
        (1, 1) => (50_000u64, 500u64),
        (1, 2) => (30_000, 300),
        (1, 3) => (20_000, 200),
        (1, 4..=10) => (10_000, 150),
        (1, 11..=20) => (5_000, 100),
        (1, _) => (2_000, 0),
        (2, 1) => (80_000, 1_000),
        (2, 2) => (50_000, 500),
        (2, 3) => (30_000, 300),
        (2, 4..=10) => (20_000, 200),
        (2, 11..=20) => (10_000, 150),
        (2, _) => (4_000, 0),
        (_, 1) => (120_000, 1_500),
        (_, 2) => (70_000, 1_000),
        (_, 3) => (50_000, 500),
        (_, 4..=10) => (30_000, 300),
        (_, 11..=20) => (15_000, 200),
        (_, _) => (6_000, 0),
    };
    let mut out = vec![RewardEntry::TowerCoin(tower_coin)];
    if treasure_coin > 0 {
        out.push(RewardEntry::TmTreasureCoin(treasure_coin));
    }
    out
}

/// Trial Tower & Purgatory Engine (`DotaData.lua`, `DotaProxy.lua` Main & TM, `timeMachine_dota_*.json`).
#[derive(Debug, Clone, Default)]
pub struct DotaTowerEngine {
    players: BTreeMap<u64, DotaPlayerState>,
}

impl DotaTowerEngine {
    pub const MAX_NORMAL_LAYER: u32 = 270;
    pub const MAX_TM_NORMAL_LAYER: u32 = 310;
    pub const DEFEAT_LIMIT: u32 = 10;

    pub fn max_normal_layer(&self, uid: u64) -> u32 {
        self.players
            .get(&uid)
            .map_or(0, |st| st.normal_max_layer)
    }

    /// Returns `dota.getInfo` / `tmDota.getInfo` matching `DotaData:parseData` (`DotaData.lua:136-166`).
    pub fn get_info(&mut self, uid: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        let normal_lives = (Self::DEFEAT_LIMIT + st.normal_buy_attack_num)
            .saturating_sub(st.defeat_num + st.normal_buy_attack_num_used);
        let elite_lives = (3 + st.elite_buy_attack_num).saturating_sub(st.elite_attack_num);
        let purgatory_lives = (3 + st.purgatory_buy_time).saturating_sub(st.purgatory_attack_time);
        let has_rank_reward = st.normal_max_layer > 0 && st.top_claimed_rank_days.is_empty();
        DtoValue::map([
            ("normal_layer", DtoValue::from(st.normal_layer)),
            ("normal_max_layer", DtoValue::from(st.normal_max_layer)),
            (
                "normal_max_attack_layer",
                DtoValue::from(st.normal_max_attack_layer),
            ),
            ("is_open", DtoValue::from(st.is_open)),
            ("defeat_num", DtoValue::from(st.defeat_num)),
            ("normal_reset_num", DtoValue::from(st.normal_reset_num)),
            (
                "normal_buy_attack_num",
                DtoValue::from(st.normal_buy_attack_num),
            ),
            (
                "normal_buy_attack_num_used",
                DtoValue::from(st.normal_buy_attack_num_used),
            ),
            ("normal_now_attack_num", DtoValue::from(normal_lives)),
            ("normal_now_attack_recover_time", DtoValue::from(0u32)),
            ("elite_attack_num", DtoValue::from(st.elite_attack_num)),
            ("elite_max_layer", DtoValue::from(st.elite_max_layer)),
            (
                "elite_buy_attack_num",
                DtoValue::from(st.elite_buy_attack_num),
            ),
            ("elite_cur_layer", DtoValue::from(st.elite_cur_layer.max(1))),
            ("elite_now_attack_num", DtoValue::from(elite_lives)),
            ("elite_now_attack_recover_time", DtoValue::from(0u32)),
            (
                "purgatory_max_layer",
                DtoValue::from(st.purgatory_max_layer),
            ),
            ("purgatory_buy_time", DtoValue::from(st.purgatory_buy_time)),
            (
                "purgatory_attack_time",
                DtoValue::from(st.purgatory_attack_time),
            ),
            (
                "purgatory_last_layer",
                DtoValue::from(st.purgatory_last_layer.max(1)),
            ),
            ("attack_num", DtoValue::from(purgatory_lives)),
            ("attack_num_recover_time", DtoValue::from(0u32)),
            ("rank_reward", DtoValue::from(has_rank_reward)),
        ])
    }

    /// Starts a Trial Tower or Purgatory battle (`dota.attack`, `dota.attackElite`, `purgatory.attackPurgatory`),
    /// returning Type A `serverData`.
    pub fn attack(
        &mut self,
        player: &PlayerState,
        layer_id: u32,
        copy_engine: &mut CopyCampaignEngine,
    ) -> Result<DtoValue, &'static str> {
        self.attack_ext(player, layer_id, false, copy_engine)
    }

    pub fn attack_ext(
        &mut self,
        player: &PlayerState,
        layer_id: u32,
        is_tm: bool,
        copy_engine: &mut CopyCampaignEngine,
    ) -> Result<DtoValue, &'static str> {
        let max_layer = if is_tm {
            Self::MAX_TM_NORMAL_LAYER
        } else {
            Self::MAX_NORMAL_LAYER
        };
        if layer_id == 0 || layer_id > max_layer {
            return Err("invalid_tower_layer");
        }
        let st = self.players.entry(player.uid).or_default();
        let lives = (Self::DEFEAT_LIMIT + st.normal_buy_attack_num)
            .saturating_sub(st.defeat_num + st.normal_buy_attack_num_used);
        if lives == 0 {
            return Err("dota_no_lives");
        }
        st.normal_max_attack_layer = st.normal_max_attack_layer.max(layer_id);

        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let (m1, m2) = stage_monster_htids(10_000 + layer_id);
        let t2 = vec![
            CombatUnit::monster(93_000_001, m1, 0, layer_id.max(1)),
            CombatUnit::monster(93_000_002, m2, 1, layer_id.max(1)),
        ];
        let drops = vec![
            RewardEntry::Copper(50_000 + i64::from(layer_id) * 5_000),
            RewardEntry::HeroSoul(100),
        ];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(
            0,
            &format!("TowerGuard_{layer_id}"),
            layer_id.max(1),
            0,
            u64::from(layer_id.max(1)) * 2_000,
            0,
        );
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &drops);
        let server_dto = sim.server_attack_dto.clone();
        copy_engine.record_battle(sim);
        Ok(server_dto)
    }

    /// Settles a Trial Tower / Elite / Purgatory floor (`dota.battleResult`, `dota.passElite`, `purgatory.passPurgatory`).
    /// `mode`: `0` = Normal, `1` = Elite, `2` = Purgatory.
    pub fn pass(
        &mut self,
        player: &mut PlayerState,
        mode: u32,
        layer_id: u32,
        is_win: bool,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if layer_id == 0 {
            return Err("invalid_tower_layer");
        }
        if !is_win {
            let st = self.players.entry(player.uid).or_default();
            if mode == 0 {
                st.defeat_num += 1;
            }
            return Ok((DtoValue::from("fail"), Vec::new()));
        }
        let mut staged_st = self.players.get(&player.uid).cloned().unwrap_or_default();
        match mode {
            0 => {
                staged_st.normal_layer = staged_st.normal_layer.max(layer_id);
                staged_st.normal_max_layer = staged_st.normal_max_layer.max(layer_id);
                staged_st.is_open = 0;
            }
            1 => {
                staged_st.elite_attack_num += 1;
                staged_st.elite_cur_layer = layer_id;
                staged_st.elite_max_layer = staged_st.elite_max_layer.max(layer_id);
            }
            _ => {
                staged_st.purgatory_attack_time += 1;
                staged_st.purgatory_last_layer = layer_id;
                staged_st.purgatory_max_layer = staged_st.purgatory_max_layer.max(layer_id);
            }
        }
        let mut pushes = grant_rewards_to_player(
            player,
            &[
                RewardEntry::Copper(50_000 + i64::from(layer_id) * 5_000),
                RewardEntry::Item { tid: 17002, qty: 1 },
            ],
            now_ts,
        )?;
        self.players.insert(player.uid, staged_st);
        if let Some(field) = player.add_currency_by_price_type(10, 500 + u64::from(layer_id) * 50) {
            pushes.push(PlayerState::build_user_update_push([field], now_ts));
        }
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Opens a chest floor in Trial Tower (`dota.openBox` / `tmDota.openBox`).
    pub fn open_box(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.open_box_ext(player, false, now_ts)
    }

    pub fn open_box_ext(
        &mut self,
        player: &mut PlayerState,
        is_tm: bool,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let max_layer = if is_tm {
            Self::MAX_TM_NORMAL_LAYER
        } else {
            Self::MAX_NORMAL_LAYER
        };
        let mut staged_st = self.players.get(&player.uid).cloned().unwrap_or_default();
        staged_st.is_open = 1;
        staged_st.normal_layer = (staged_st.normal_layer + 1).min(max_layer);
        staged_st.normal_max_layer = staged_st.normal_max_layer.max(staged_st.normal_layer);
        let mut pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(30), RewardEntry::Item { tid: 30002, qty: 1 }],
            now_ts,
        )?;
        self.players.insert(player.uid, staged_st);
        if let Some(field) = player.add_currency_by_price_type(10, 1_000) {
            pushes.push(PlayerState::build_user_update_push([field], now_ts));
        }
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Sweeps Trial Tower / Elite / Purgatory (`dota.sweep`, `dota.sweepElite`, `purgatory.sweepPurgatory`).
    pub fn sweep(
        &mut self,
        player: &mut PlayerState,
        mode: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let mut staged_st = self.players.get(&player.uid).cloned().unwrap_or_default();
        match mode {
            0 => {
                if staged_st.normal_layer >= staged_st.normal_max_layer {
                    return Err("nothing_to_sweep");
                }
                staged_st.normal_layer += 1;
            }
            1 => {
                if staged_st.elite_max_layer == 0 {
                    return Err("nothing_to_sweep");
                }
                staged_st.elite_attack_num += 1;
            }
            _ => {
                if staged_st.purgatory_max_layer == 0 {
                    return Err("nothing_to_sweep");
                }
                staged_st.purgatory_attack_time += 1;
            }
        }
        let mut pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(60_000)], now_ts)?;
        self.players.insert(player.uid, staged_st);
        if let Some(field) = player.add_currency_by_price_type(10, 500) {
            pushes.push(PlayerState::build_user_update_push([field], now_ts));
        }
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Resets Normal Trial Tower back to floor 0 (`dota.reset` / `tmDota.reset`).
    pub fn reset(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let st = self.players.entry(player.uid).or_default();
        let cost = if st.normal_reset_num == 0 { 0i64 } else { 50i64 };
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        player.gold -= cost;
        st.normal_reset_num += 1;
        st.normal_layer = 0;
        st.defeat_num = 0;
        st.is_open = 0;
        let pushes = if cost > 0 {
            vec![PlayerState::build_user_update_push(
                [("gold", DtoValue::from(player.gold))],
                now_ts,
            )]
        } else {
            Vec::new()
        };
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Buys extra attempts (`mode`: `0` = Normal, `1` = Elite, `2` = Purgatory).
    pub fn buy_atk_num(
        &mut self,
        player: &mut PlayerState,
        mode: u32,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if count == 0 {
            return Err("invalid_count");
        }
        let unit_cost = match mode {
            0 => 50i64,
            1 => 30i64,
            _ => 100i64,
        };
        let cost = unit_cost
            .checked_mul(i64::from(count))
            .ok_or("price_overflow")?;
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        let cur_val = self.players.get(&player.uid).map_or(0, |s| match mode {
            0 => s.normal_buy_attack_num,
            1 => s.elite_buy_attack_num,
            _ => s.purgatory_buy_time,
        });
        let new_val = cur_val.checked_add(count).ok_or("buy_limit_reached")?;
        player.gold -= cost;
        let st = self.players.entry(player.uid).or_default();
        match mode {
            0 => st.normal_buy_attack_num = new_val,
            1 => st.elite_buy_attack_num = new_val,
            _ => st.purgatory_buy_time = new_val,
        }
        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Quick-sweeps Normal Trial Tower from `normal_layer` up to `normal_max_layer`
    /// (`dota.sweepNormalTowerQuick`, `DotaProxy.lua:479-540`).
    pub fn quick_sweep(
        &mut self,
        player: &mut PlayerState,
        is_tm: bool,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let max_cap = if is_tm {
            Self::MAX_TM_NORMAL_LAYER
        } else {
            Self::MAX_NORMAL_LAYER
        };
        let mut staged_st = self.players.get(&player.uid).cloned().unwrap_or_default();
        if staged_st.normal_layer >= staged_st.normal_max_layer {
            return Err("nothing_to_sweep");
        }
        let target = staged_st.normal_max_layer.min(max_cap);
        let mut total_copper: i64 = 0;
        let mut total_tower_coin: u64 = 0;
        let mut box_count: u32 = 0;
        for floor in (staged_st.normal_layer + 1)..=target {
            total_copper += 50_000 + i64::from(floor) * 5_000;
            total_tower_coin += 500 + u64::from(floor) * 50;
            if floor % 5 == 0 {
                box_count += 1;
            }
        }
        staged_st.normal_layer = target;
        staged_st.is_open = 0;

        let mut rewards = vec![RewardEntry::Copper(total_copper)];
        if box_count > 0 {
            rewards.push(RewardEntry::Item {
                tid: 19_178,
                qty: box_count * 10,
            });
        }
        let mut pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.players.insert(player.uid, staged_st);
        if let Some(field) = player.add_currency_by_price_type(10, total_tower_coin) {
            pushes.push(PlayerState::build_user_update_push([field], now_ts));
        }
        Ok((DtoValue::from("ok"), pushes))
    }

    /// One-key sweeps Time Machine Normal Trial Tower (`tmDota.oneKeySweepNormalTower`,
    /// `DotaProxy.lua:492-530` in `game_TM`), returning `{ dota_reward, box_reward, layer }`.
    pub fn one_key_sweep_normal_tower(
        &mut self,
        player: &mut PlayerState,
        is_tm: bool,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let max_cap = if is_tm {
            Self::MAX_TM_NORMAL_LAYER
        } else {
            Self::MAX_NORMAL_LAYER
        };
        let mut staged_st = self.players.get(&player.uid).cloned().unwrap_or_default();
        let start_layer = staged_st.normal_layer;
        let end_layer = if staged_st.normal_layer < staged_st.normal_max_layer {
            staged_st.normal_max_layer.min(max_cap)
        } else if staged_st.normal_layer < max_cap {
            (staged_st.normal_layer + 5).min(max_cap)
        } else {
            return Err("nothing_to_sweep");
        };

        let mut total_copper: i64 = 0;
        let mut total_tower_coin: u64 = 0;
        let mut box_key_qty: u32 = 0;
        for floor in (start_layer + 1)..=end_layer {
            total_copper += 50_000 + i64::from(floor) * 5_000;
            total_tower_coin += 500 + u64::from(floor) * 50;
            if floor % 5 == 0 {
                box_key_qty += 20;
            }
        }
        staged_st.normal_layer = end_layer;
        staged_st.normal_max_layer = staged_st.normal_max_layer.max(end_layer);
        staged_st.normal_max_attack_layer = staged_st.normal_max_attack_layer.max(end_layer);
        staged_st.is_open = 0;

        let dota_entries = vec![
            RewardEntry::TowerCoin(total_tower_coin),
            RewardEntry::Copper(total_copper),
        ];
        let box_entries: Vec<RewardEntry> = if box_key_qty > 0 {
            vec![RewardEntry::Item {
                tid: 19_178,
                qty: box_key_qty,
            }]
        } else {
            Vec::new()
        };
        let mut all_grants = dota_entries.clone();
        all_grants.extend(box_entries.iter().copied());
        let pushes = grant_rewards_to_player(player, &all_grants, now_ts)?;
        self.players.insert(player.uid, staged_st);

        let dota_reward_dto: Vec<DtoValue> = dota_entries
            .into_iter()
            .map(RewardEntry::to_triplet_dto)
            .collect();
        let box_reward_dto: Vec<DtoValue> = box_entries
            .into_iter()
            .map(RewardEntry::to_triplet_dto)
            .collect();
        let ret = DtoValue::map([
            ("dota_reward", DtoValue::Array(dota_reward_dto)),
            ("box_reward", DtoValue::Array(box_reward_dto)),
            ("layer", DtoValue::from(end_layer)),
        ]);
        Ok((ret, pushes))
    }

    // --- Time Machine Trial Tower Ranking (`timeMachineDotaTop.*`) ---

    /// Returns `timeMachineDotaTop.getInfo` (`DotaProxy.lua:447-465` & `DotaData.lua:203-206`).
    pub fn top_get_info(&mut self, uid: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        DtoValue::map([
            ("err", DtoValue::from("ok")),
            ("curStage", DtoValue::from(1u32)),
            ("isRecDay", DtoValue::from(st.top_is_rec_day)),
        ])
    }

    /// Returns `timeMachineDotaTop.getLayerRank` (`DotaProxy.lua:367-381`, `DotaRankPanel.lua:335-337`, `RankUserCell.lua`).
    pub fn top_get_layer_rank(
        &mut self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let _ = self.players.entry(player.uid).or_default();
        let server_num = parse_server_id_num(&player.server_id);
        let mut entries: Vec<(u64, String, u32, u64, u32, u32, String)> = all_players
            .values()
            .map(|p| {
                let layer = self.players.get(&p.uid).map_or(0, |s| s.normal_max_layer);
                (
                    p.uid,
                    p.uname.clone(),
                    layer,
                    p.fight_force(),
                    p.utid.max(1),
                    p.dress_id,
                    p.pid.clone(),
                )
            })
            .collect();
        entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.3.cmp(&a.3)));

        let mut self_rank = 0u32;
        let mut rank_list = Vec::with_capacity(entries.len().min(50));
        for (idx, (uid, uname, layer, fc, utid, dress_id, pid)) in
            entries.into_iter().take(50).enumerate()
        {
            let r = (idx + 1) as u32;
            if uid == player.uid {
                self_rank = r;
            }
            let mut row = vec![
                ("rank", DtoValue::from(r)),
                ("server_id", DtoValue::from(server_num)),
                ("uid", DtoValue::from(uid)),
                ("pid", DtoValue::from(pid)),
                ("uname", DtoValue::from(uname)),
                ("guild_name", DtoValue::from("")),
                ("layer", DtoValue::from(layer)),
                ("fight_force", DtoValue::from(fc)),
                ("utid", DtoValue::from(utid)),
                ("quality", DtoValue::from(5u32)),
                ("avatar_id", DtoValue::from(utid)),
                ("title_id", DtoValue::from(0u32)),
            ];
            if dress_id > 0 {
                row.push(("dress_id", DtoValue::from(dress_id)));
            }
            rank_list.push(DtoValue::map(row));
        }

        let my_layer = self
            .players
            .get(&player.uid)
            .map_or(0, |s| s.normal_max_layer);
        let mut self_row = vec![
            ("uname", DtoValue::from(player.uname.as_str())),
            ("guild_name", DtoValue::from("")),
            ("layer", DtoValue::from(my_layer)),
            ("fight_force", DtoValue::from(player.fight_force())),
            ("rank", DtoValue::from(self_rank)),
            ("utid", DtoValue::from(normalize_protagonist_utid(player.utid, player.uid))),
            ("quality", DtoValue::from(5u32)),
            ("avatar_id", DtoValue::from(normalize_protagonist_utid(player.utid, player.uid))),
            ("title_id", DtoValue::from(0u32)),
        ];
        if player.dress_id > 0 {
            self_row.push(("dress_id", DtoValue::from(player.dress_id)));
        }

        DtoValue::map([
            ("err", DtoValue::from("ok")),
            ("teamType", DtoValue::from(1u32)),
            ("self", DtoValue::map(self_row)),
            ("rank", DtoValue::Array(rank_list)),
        ])
    }

    /// Returns `timeMachineDotaTop.getRankHistory` (`DotaProxy.lua:383-399` & `RankAccountCell.lua`).
    pub fn top_get_rank_history(&mut self, uid: u64, now_ts: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        let mut history = Vec::new();
        let yesterday_ts = (now_ts / 86_400).saturating_sub(1) * 86_400;
        if st.normal_max_layer > 0 || !st.top_claimed_rank_days.is_empty() {
            let claimed = st.top_claimed_rank_days.contains(&yesterday_ts);
            history.push(DtoValue::map([
                ("activityDay", DtoValue::from(yesterday_ts)),
                ("layer", DtoValue::from(st.normal_max_layer.max(1))),
                ("rank", DtoValue::from(1u32)),
                ("teamType", DtoValue::from(1u32)),
                ("isRewardRec", DtoValue::from(claimed)),
            ]));
        }
        DtoValue::map([
            ("err", DtoValue::from("ok")),
            ("rankInfo", DtoValue::Array(history)),
        ])
    }

    /// Claims daily Tower Rank free gift (`timeMachineDotaTop.recTodayReward`, `DotaProxy.lua:401-421`).
    pub fn top_rec_today_reward(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if self.players.get(&player.uid).is_some_and(|st| st.top_is_rec_day == 1) {
            return Ok((DtoValue::from("received"), Vec::new()));
        }
        let pushes = grant_rewards_to_player(player, &[RewardEntry::TowerCoin(10_000)], now_ts)?;
        self.players.entry(player.uid).or_default().top_is_rec_day = 1;
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Claims Tower Rank history settlement reward (`timeMachineDotaTop.recRankReward`, `DotaProxy.lua:423-445`).
    pub fn top_rec_rank_reward(
        &mut self,
        player: &mut PlayerState,
        activity_day: u64,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let day = if activity_day == 0 {
            (now_ts / 86_400).saturating_sub(1) * 86_400
        } else {
            activity_day
        };
        if self
            .players
            .get(&player.uid)
            .is_some_and(|st| st.top_claimed_rank_days.contains(&day))
        {
            return Ok((DtoValue::from("received"), Vec::new()));
        }
        let rewards = dota_rank_rewards_for(1, 1);
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.players
            .entry(player.uid)
            .or_default()
            .top_claimed_rank_days
            .insert(day);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let st = self.players.get(&uid)?;
        if st.normal_layer == 0
            && st.normal_max_layer == 0
            && st.normal_reset_num == 0
            && st.elite_max_layer == 0
            && st.purgatory_max_layer == 0
            && st.top_is_rec_day == 0
            && st.top_claimed_rank_days.is_empty()
        {
            return None;
        }
        let claimed: Vec<DtoValue> = st
            .top_claimed_rank_days
            .iter()
            .copied()
            .map(DtoValue::from)
            .collect();
        Some(DtoValue::map([
            ("normal_layer", DtoValue::from(st.normal_layer)),
            ("normal_max_layer", DtoValue::from(st.normal_max_layer)),
            (
                "normal_max_attack_layer",
                DtoValue::from(st.normal_max_attack_layer),
            ),
            ("is_open", DtoValue::from(st.is_open)),
            ("defeat_num", DtoValue::from(st.defeat_num)),
            ("normal_reset_num", DtoValue::from(st.normal_reset_num)),
            (
                "normal_buy_attack_num",
                DtoValue::from(st.normal_buy_attack_num),
            ),
            (
                "normal_buy_attack_num_used",
                DtoValue::from(st.normal_buy_attack_num_used),
            ),
            ("elite_attack_num", DtoValue::from(st.elite_attack_num)),
            ("elite_max_layer", DtoValue::from(st.elite_max_layer)),
            (
                "elite_buy_attack_num",
                DtoValue::from(st.elite_buy_attack_num),
            ),
            ("elite_cur_layer", DtoValue::from(st.elite_cur_layer)),
            ("purgatory_max_layer", DtoValue::from(st.purgatory_max_layer)),
            ("purgatory_buy_time", DtoValue::from(st.purgatory_buy_time)),
            (
                "purgatory_attack_time",
                DtoValue::from(st.purgatory_attack_time),
            ),
            ("purgatory_last_layer", DtoValue::from(st.purgatory_last_layer)),
            ("top_is_rec_day", DtoValue::from(st.top_is_rec_day)),
            ("top_claimed_days", DtoValue::Array(claimed)),
        ]))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        let st = self.players.entry(uid).or_default();
        st.normal_layer = m.get("normal_layer").and_then(DtoValue::as_u32).unwrap_or(0);
        st.normal_max_layer = m
            .get("normal_max_layer")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.normal_max_attack_layer = m
            .get("normal_max_attack_layer")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.is_open = m.get("is_open").and_then(DtoValue::as_u32).unwrap_or(0);
        st.defeat_num = m.get("defeat_num").and_then(DtoValue::as_u32).unwrap_or(0);
        st.normal_reset_num = m
            .get("normal_reset_num")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.normal_buy_attack_num = m
            .get("normal_buy_attack_num")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.normal_buy_attack_num_used = m
            .get("normal_buy_attack_num_used")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.elite_attack_num = m
            .get("elite_attack_num")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.elite_max_layer = m
            .get("elite_max_layer")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.elite_buy_attack_num = m
            .get("elite_buy_attack_num")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.elite_cur_layer = m
            .get("elite_cur_layer")
            .and_then(DtoValue::as_u32)
            .unwrap_or(1);
        st.purgatory_max_layer = m
            .get("purgatory_max_layer")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.purgatory_buy_time = m
            .get("purgatory_buy_time")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.purgatory_attack_time = m
            .get("purgatory_attack_time")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        st.purgatory_last_layer = m
            .get("purgatory_last_layer")
            .and_then(DtoValue::as_u32)
            .unwrap_or(1);
        st.top_is_rec_day = m
            .get("top_is_rec_day")
            .and_then(DtoValue::as_u32)
            .unwrap_or(0);
        if let Some(arr) = m.get("top_claimed_days").and_then(DtoValue::as_array) {
            st.top_claimed_rank_days = arr.iter().filter_map(DtoValue::as_u64).collect();
        }
    }
}

// ============================================================================
// Section 2.5: Awake Copy, World Boss / Fiend / Rebel, Discover, Devil & Soaring
// ============================================================================

/// Awake Copy Co-op Engine (`AwakeCopyData.lua`, `awakeCopy.*`, `team.*`).
#[derive(Debug, Clone, Default)]
pub struct AwakeCopyEngine {
    passed: BTreeMap<u64, BTreeSet<u32>>,
    left_attack_num: BTreeMap<u64, u32>,
    left_help_num: BTreeMap<u64, u32>,
    buy_num: BTreeMap<u64, u32>,
}

impl AwakeCopyEngine {
    /// Returns `awakeCopy.getAwakeCopyInfo` / `tmAwakeCopy.getAwakeCopyInfo` (`AwakeCopyData.lua:90-102`).
    pub fn get_info(&mut self, uid: u64) -> DtoValue {
        let pass_arr: Vec<DtoValue> = self
            .passed
            .entry(uid)
            .or_default()
            .iter()
            .copied()
            .map(DtoValue::from)
            .collect();
        let atk = *self.left_attack_num.entry(uid).or_insert(3);
        let help = *self.left_help_num.entry(uid).or_insert(3);
        let buy = *self.buy_num.entry(uid).or_insert(0);
        DtoValue::map([
            ("pass_str", DtoValue::Array(pass_arr)),
            ("last_attack_num", DtoValue::from(atk)),
            ("last_help_num", DtoValue::from(help)),
            ("buy_num", DtoValue::from(buy)),
        ])
    }

    pub fn get_room_list() -> DtoValue {
        DtoValue::Array(Vec::new())
    }

    pub fn quick_battle(
        &mut self,
        player: &mut PlayerState,
        copy_id: u32,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let cur_atk = self.left_attack_num.get(&player.uid).copied().unwrap_or(3);
        if cur_atk == 0 {
            return Err("awake_copy_no_attempts");
        }

        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let (m1, _) = stage_monster_htids(copy_id);
        let t2 = vec![CombatUnit::monster(94_000_001, m1, 0, player.level.max(1))];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, "Giác Tỉnh Thủ Lĩnh", player.level.max(1), 0, 10_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let report_blob = sim.to_amf3_report_bytes();

        let rewards = [RewardEntry::Copper(25_000), RewardEntry::Item { tid: 17002, qty: 2 }];
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        copy_engine.record_battle(sim);
        *self.left_attack_num.entry(player.uid).or_insert(3) = cur_atk - 1;
        self.passed
            .entry(player.uid)
            .or_default()
            .insert(copy_id.max(1));
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("brid", DtoValue::from(brid)),
                ("fightRet", DtoValue::Bytes(report_blob)),
                ("drop", build_copy_drop_dto(&rewards)),
            ]),
            pushes,
        ))
    }

    pub fn buy_num(
        &mut self,
        player: &mut PlayerState,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if count == 0 {
            return Err("invalid_count");
        }
        let cost = i64::from(count).checked_mul(30).ok_or("price_overflow")?;
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        let cur_buy = self.buy_num.get(&player.uid).copied().unwrap_or(0);
        let cur_left = self.left_attack_num.get(&player.uid).copied().unwrap_or(3);
        let new_buy = cur_buy.checked_add(count).ok_or("buy_limit_reached")?;
        let new_left = cur_left.checked_add(count).ok_or("buy_limit_reached")?;
        player.gold -= cost;
        self.buy_num.insert(player.uid, new_buy);
        self.left_attack_num.insert(player.uid, new_left);
        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((DtoValue::from("ok"), pushes))
    }
}

#[derive(Debug, Clone)]
pub struct RebelPlayerState {
    pub atk_count: u32,
    pub use_count: u32,
    pub damage: u64,
    pub max_damage: u64,
    pub share_count: u32,
    pub attack_share_count: u32,
    pub last_recovery_time: u64,
    pub damage_reward_claimed: BTreeSet<u32>,
}

impl Default for RebelPlayerState {
    fn default() -> Self {
        Self {
            atk_count: 10,
            use_count: 0,
            damage: 0,
            max_damage: 0,
            share_count: 0,
            attack_share_count: 0,
            last_recovery_time: 0,
            damage_reward_claimed: BTreeSet::new(),
        }
    }
}

pub const REBEL_RECOVER_SECS: u64 = 3_600;

/// Exact `rebel.db.rebel_config` row 1 `attack_limit` schedule by player level.
pub const fn rebel_attack_limit_for_level(level: u32) -> u32 {
    match level {
        0..=44 => 10,
        45..=49 => 11,
        50..=54 => 12,
        55..=59 => 13,
        60..=64 => 14,
        65..=69 => 16,
        70..=74 => 18,
        75..=79 => 20,
        80..=84 => 22,
        85..=89 => 24,
        90..=100 => 26,
        101..=110 => 28,
        _ => 30,
    }
}

/// World Boss, Fiend & Rebel Suppression Engine (`WorldBossData.lua`, `FiendData.lua`, `RebelData.lua`, `RebelProxy.lua`).
///
/// **CRITICAL SHOP DEPENDENCY**: All 26 `BaseShopProxy` shops require `RebelData` (`rebel.getRebelInfo` / `rebel.getInfo`)
/// to initialize without throwing in `RebelData:parseData(data)` (`RebelData.lua:53-122`).
#[derive(Debug, Clone)]
pub struct WorldBossAndRebelEngine {
    pub boss_max_hp: i64,
    pub boss_cur_hp: i64,
    pub fiend_max_hp: i64,
    pub fiend_cur_hp: i64,
    boss_damage: BTreeMap<u64, u64>,
    boss_attack_num: BTreeMap<u64, u32>,
    boss_last_attack_time: BTreeMap<u64, u64>,
    rebel_players: BTreeMap<u64, RebelPlayerState>,
}

impl Default for WorldBossAndRebelEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl WorldBossAndRebelEngine {
    pub fn new() -> Self {
        Self {
            boss_max_hp: 10_000_000,
            boss_cur_hp: 10_000_000,
            fiend_max_hp: 5_000_000,
            fiend_cur_hp: 5_000_000,
            boss_damage: BTreeMap::new(),
            boss_attack_num: BTreeMap::new(),
            boss_last_attack_time: BTreeMap::new(),
            rebel_players: BTreeMap::new(),
        }
    }

    fn normalize_rebel_recovery(st: &mut RebelPlayerState, player_level: u32, now_ts: u64) {
        let max_atk = rebel_attack_limit_for_level(player_level);
        if st.last_recovery_time == 0 || st.last_recovery_time > now_ts {
            st.last_recovery_time = now_ts;
        }
        if st.atk_count >= max_atk {
            st.last_recovery_time = now_ts;
            return;
        }
        let elapsed = now_ts.saturating_sub(st.last_recovery_time);
        let ticks = (elapsed / REBEL_RECOVER_SECS) as u32;
        if ticks > 0 {
            st.atk_count = st.atk_count.saturating_add(ticks).min(max_atk);
            if st.atk_count >= max_atk {
                st.last_recovery_time = now_ts;
            } else {
                st.last_recovery_time = st
                    .last_recovery_time
                    .saturating_add(u64::from(ticks) * REBEL_RECOVER_SECS);
            }
        }
    }

    /// Exact `rebel.getRebelInfo` / `rebel.getInfo` / `tmRebel.getInfo` response required by `RebelData:parseData`
    /// (`RebelData.lua:53-122` & `:399-437`) so NONE of the 26 `BaseShopProxy` shops ever hang on `DataLoading`!
    pub fn get_rebel_info(&mut self, player: &PlayerState, now_ts: u64) -> DtoValue {
        let st = self.rebel_players.entry(player.uid).or_default();
        Self::normalize_rebel_recovery(st, player.level, now_ts);
        let claimed_arr: Vec<DtoValue> = st
            .damage_reward_claimed
            .iter()
            .copied()
            .map(DtoValue::from)
            .collect();
        let self_rebel = DtoValue::map([
            ("killer", DtoValue::from(0u64)),
            (
                "va_reward",
                DtoValue::map([
                    ("find_drop", DtoValue::Map(BTreeMap::new())),
                    ("kill_drop", DtoValue::Map(BTreeMap::new())),
                ]),
            ),
        ]);

        DtoValue::map([
            ("level_record", DtoValue::from(player.level.max(1))),
            ("have_reward", DtoValue::from(false)),
            ("max_damage", DtoValue::from(st.max_damage)),
            ("damage", DtoValue::from(st.damage)),
            ("total_exploit", DtoValue::from(st.damage)),
            ("use_count", DtoValue::from(st.use_count)),
            ("atk_count", DtoValue::from(st.atk_count)),
            ("last_recovery_time", DtoValue::from(st.last_recovery_time)),
            ("share_count", DtoValue::from(st.share_count)),
            ("attack_share_count", DtoValue::from(st.attack_share_count)),
            ("is_have_rebel", DtoValue::from(false)),
            ("self_rebel", self_rebel),
            ("damage_reward", DtoValue::Array(claimed_arr)),
        ])
    }

    /// Returns `rebel.enter` (`RebelProxy:parseData`).
    pub fn enter_rebel(&mut self, player: &PlayerState) -> DtoValue {
        let mut extend_info = BTreeMap::new();
        extend_info.insert(
            player.uid.to_string(),
            DtoValue::map([
                ("uname", DtoValue::from(player.uname.as_str())),
                ("utid", DtoValue::from(player.utid.max(1))),
                ("dress_id", DtoValue::from(player.dress_id)),
                ("guild_name", DtoValue::from(player.guild_name.as_str())),
            ]),
        );
        DtoValue::map([
            ("rebel", DtoValue::Array(Vec::new())),
            ("extendInfo", DtoValue::Map(extend_info)),
            ("max_damage_rank", DtoValue::from(-1i32)),
            ("damage_rank", DtoValue::from(-1i32)),
            ("specialTimeIndex", DtoValue::from(1u32)),
        ])
    }

    /// Attacks a rebel army (`rebel.attack`, `args = [rebelId, attackMode]`).
    pub fn attack_rebel(
        &mut self,
        player: &mut PlayerState,
        rebel_id: u64,
        attack_mode: u32,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let cost_count = if attack_mode == 2 { 2u32 } else { 1u32 };
        let mut staged_st = self.rebel_players.get(&player.uid).cloned().unwrap_or_default();
        Self::normalize_rebel_recovery(&mut staged_st, player.level, now_ts);
        if staged_st.atk_count < cost_count {
            return Err("not_enough_rebel_atk");
        }
        staged_st.atk_count -= cost_count;
        staged_st.last_recovery_time = now_ts;

        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(95_000_001, 500_101, 0, player.level.max(1))];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, "Quân Phản Loạn", player.level.max(1), 0, 8_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let dmg: u64 = sim
            .steps
            .iter()
            .filter(|s| t1.iter().any(|u| u.hid == s.attacker_hid))
            .map(|s| s.damage.max(0) as u64)
            .sum::<u64>()
            .max(1_000);
        let report_blob = sim.to_amf3_report_bytes();

        let pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(15_000)], now_ts)?;
        copy_engine.record_battle(sim);
        staged_st.damage = staged_st.damage.saturating_add(dmg);
        staged_st.max_damage = staged_st.max_damage.max(dmg);
        self.rebel_players.insert(player.uid, staged_st);
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("brid", DtoValue::from(brid)),
            ("damage", DtoValue::from(dmg)),
            ("cost_count", DtoValue::from(cost_count)),
            ("damage_rank", DtoValue::from(1u32)),
            ("max_damage_rank", DtoValue::from(1u32)),
            ("battle_record", DtoValue::Bytes(report_blob)),
            (
                "rebel",
                DtoValue::map([
                    ("id", DtoValue::from(rebel_id.max(1))),
                    ("killer", DtoValue::from(player.uid)),
                    ("hp", DtoValue::from(0u32)),
                    ("atk_count", DtoValue::from(1u32)),
                    ("die_time", DtoValue::from(now_ts)),
                    ("can_thank", DtoValue::from(0u32)),
                ]),
            ),
        ]);
        Ok((ret, pushes))
    }

    pub fn buy_rebel_atk_num(
        &mut self,
        player: &mut PlayerState,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if count == 0 {
            return Err("invalid_count");
        }
        let (new_atk, new_use) = {
            let cur = self.rebel_players.get(&player.uid);
            let cur_atk = cur.map_or(10, |s| s.atk_count);
            let cur_use = cur.map_or(0, |s| s.use_count);
            (
                cur_atk.checked_add(count).ok_or("buy_limit_reached")?,
                cur_use.checked_add(count).ok_or("buy_limit_reached")?,
            )
        };
        let mut pushes = Vec::new();
        if player.bag.count_by_tid(15007) >= count {
            let deltas = player.bag.consume_item(15007, count)?;
            if let Some(bp) = crate::player::BagState::build_update_push(&deltas, now_ts) {
                pushes.push(bp);
            }
        } else {
            let cost = i64::from(count).checked_mul(5).ok_or("price_overflow")?;
            if player.gold < cost {
                return Err("not_enough_gold");
            }
            player.gold -= cost;
            pushes.push(PlayerState::build_user_update_push(
                [("gold", DtoValue::from(player.gold))],
                now_ts,
            ));
        }
        let st = self.rebel_players.entry(player.uid).or_default();
        st.atk_count = new_atk;
        st.use_count = new_use;
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Returns `boss.getBossData` (`WorldBossData:parseData` at `WorldBossData.lua:37-51`).
    pub fn get_boss_data(&self, player: &PlayerState, now_ts: u64) -> DtoValue {
        let atk_hp = self.boss_damage.get(&player.uid).copied().unwrap_or(0);
        DtoValue::map([
            (
                "atker",
                DtoValue::map([
                    ("uid", DtoValue::from(player.uid)),
                    ("uname", DtoValue::from(player.uname.as_str())),
                    ("rank", DtoValue::from(if atk_hp > 0 { 1u32 } else { 0u32 })),
                    ("atk_hp", DtoValue::from(atk_hp)),
                    ("inspire_num", DtoValue::from(0u32)),
                    ("revive_num", DtoValue::from(0u32)),
                    ("cd_time", DtoValue::from(0u64)),
                ]),
            ),
            (
                "boss",
                DtoValue::map([
                    ("id", DtoValue::from(1u32)),
                    ("level", DtoValue::from(50u32)),
                    ("hp", DtoValue::from(self.boss_cur_hp.max(0))),
                    ("maxHp", DtoValue::from(self.boss_max_hp)),
                    ("start_time", DtoValue::from(now_ts)),
                ]),
            ),
            (
                "shop",
                DtoValue::map([
                    ("maxHp", DtoValue::from(atk_hp)),
                    ("total_atk_num", DtoValue::from(u32::from(atk_hp > 0))),
                ]),
            ),
            ("top", DtoValue::Array(Vec::new())),
            ("killer", DtoValue::Map(BTreeMap::new())),
        ])
    }

    /// Attacks World Boss (`boss.attack`).
    pub fn attack_boss(
        &mut self,
        player: &mut PlayerState,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(95_100_001, 500_101, 0, 50)];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, "Trương Giác Ma Hóa", 50, 0, 500_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let dmg = (player.fight_force() / 2).max(5_000);
        let report_blob = sim.to_amf3_report_bytes();

        let pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(25_000)], now_ts)?;
        copy_engine.record_battle(sim);
        self.boss_cur_hp = (self.boss_cur_hp - dmg as i64).max(0);
        *self.boss_damage.entry(player.uid).or_insert(0) += dmg;
        *self.boss_attack_num.entry(player.uid).or_insert(0) += 1;
        self.boss_last_attack_time.insert(player.uid, now_ts);
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from(1u32)),
                ("brid", DtoValue::from(brid)),
                ("atk_hp", DtoValue::from(dmg)),
                ("attack_time", DtoValue::from(now_ts)),
                ("damage", DtoValue::from(dmg)),
                ("boss_hp", DtoValue::from(self.boss_cur_hp)),
                ("br", DtoValue::Bytes(report_blob.clone())),
                ("fightRet", DtoValue::Bytes(report_blob)),
            ]),
            pushes,
        ))
    }

    /// Returns `boss.getFiendInfo` (`BossProxy:parseData` at `BossProxy.lua:62-84`).
    pub fn get_boss_fiend_info(&self, player: &PlayerState, now_ts: u64) -> DtoValue {
        let atk_hp = self.boss_damage.get(&player.uid).copied().unwrap_or(0);
        let atk_num = self.boss_attack_num.get(&player.uid).copied().unwrap_or(0);
        let attack_time = self
            .boss_last_attack_time
            .get(&player.uid)
            .copied()
            .unwrap_or(0);
        DtoValue::map([
            (
                "boss",
                DtoValue::map([
                    ("boss_id", DtoValue::from(1u32)),
                    ("id", DtoValue::from(1u32)),
                    ("hp", DtoValue::from(self.boss_cur_hp.max(0))),
                    ("max_hp", DtoValue::from(self.boss_max_hp)),
                    ("maxHp", DtoValue::from(self.boss_max_hp)),
                    ("level", DtoValue::from(50u32)),
                    ("va_box_record", DtoValue::Array(Vec::new())),
                    ("va_kill_uid", DtoValue::Array(Vec::new())),
                    ("yesterday_list", DtoValue::Array(Vec::new())),
                    ("gen_time", DtoValue::from(now_ts)),
                ]),
            ),
            (
                "atker",
                DtoValue::map([
                    ("uid", DtoValue::from(player.uid)),
                    ("va_open_envelope", DtoValue::Array(Vec::new())),
                    ("is_out_line", DtoValue::from(0u32)),
                    ("atk_hp", DtoValue::from(atk_hp)),
                    ("attack_time", DtoValue::from(attack_time)),
                    ("attack_num", DtoValue::from(atk_num)),
                    ("buy_num", DtoValue::from(0u32)),
                    ("rank", DtoValue::from(if atk_hp > 0 { 1u32 } else { 0u32 })),
                ]),
            ),
            ("yesterday_list", DtoValue::Array(Vec::new())),
            ("envelope_close", DtoValue::from(0u32)),
            ("open_gold_list", DtoValue::Array(Vec::new())),
            ("open_gold_min", DtoValue::from(0u32)),
        ])
    }

    /// Returns `fiend.getFiendInfo` / `fiend.enter` (`FiendData:parseData` at `FiendData.lua:44-57`).
    pub fn get_fiend_info(&self, now_ts: u64) -> DtoValue {
        DtoValue::map([
            ("is_open_box", DtoValue::from(false)),
            ("kill_uid", DtoValue::from(0u64)),
            (
                "magic",
                DtoValue::map([
                    ("cur_magic", DtoValue::from(0u32)),
                    ("max_magic", DtoValue::from(100u32)),
                    ("level", DtoValue::from(1u32)),
                    ("reset_time", DtoValue::from(now_ts)),
                ]),
            ),
            (
                "fiend",
                DtoValue::map([
                    ("id", DtoValue::from(1u32)),
                    ("fiend_id", DtoValue::from(1u32)),
                    ("hp", DtoValue::from(self.fiend_cur_hp.max(0))),
                    ("max_hp", DtoValue::from(self.fiend_max_hp)),
                    ("maxHp", DtoValue::from(self.fiend_max_hp)),
                    ("gen_time", DtoValue::from(now_ts)),
                ]),
            ),
            (
                "atker",
                DtoValue::map([
                    ("his_max_damage", DtoValue::from(1u64)),
                    ("cd_time", DtoValue::from(0u64)),
                    ("atk_num", DtoValue::from(5u32)),
                    ("buy_num", DtoValue::from(0u32)),
                    ("total_atk_hp", DtoValue::from(0u64)),
                    ("rank", DtoValue::from(0u32)),
                    ("atk_time", DtoValue::from(0u64)),
                    ("max_atk_hp", DtoValue::from(0u64)),
                ]),
            ),
        ])
    }
}

/// Territory Patrol & Suppression Engine (`DiscoverData.lua`, `DiscoverProxy.lua`, `discover.*`).
#[derive(Debug, Clone, Default)]
pub struct DiscoverEngine {
    passed_cities: BTreeMap<u64, BTreeSet<u32>>,
    patrolling_cities: BTreeMap<(u64, u32), u64>,
    elite_max_layer: BTreeMap<u64, u32>,
    elite_attack_num: BTreeMap<u64, u32>,
    elite_buy_num: BTreeMap<u64, u32>,
}

impl DiscoverEngine {
    /// Returns `discover.getRewardCity` (`DiscoverData:parseData`).
    pub fn get_reward_city(&self, uid: u64) -> DtoValue {
        let pass_city: Vec<DtoValue> = self
            .passed_cities
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let elite_max = self.elite_max_layer.get(&uid).copied().unwrap_or(0);
        let elite_atk = self.elite_attack_num.get(&uid).copied().unwrap_or(0);
        let elite_buy = self.elite_buy_num.get(&uid).copied().unwrap_or(0);
        DtoValue::map([
            ("reward", DtoValue::Array(Vec::new())),
            ("pass_city", DtoValue::Array(pass_city)),
            ("kill_num", DtoValue::Array(Vec::new())),
            ("elite_max_layer", DtoValue::from(elite_max)),
            ("elite_cur_layer", DtoValue::from((elite_max + 1).max(1))),
            ("elite_attack_num", DtoValue::from(elite_atk)),
            ("elite_buy_attack_num", DtoValue::from(elite_buy)),
        ])
    }

    fn discover_monster_id(city_id: u32) -> u32 {
        ((city_id.saturating_sub(1)) % 5) + 1
    }

    /// Returns `discover.getDiscover` (`args = [cityId]`) so clicking a city never hangs `DataLoading`!
    pub fn get_discover(&self, uid: u64, city_id: u32) -> DtoValue {
        let is_pass = self
            .passed_cities
            .get(&uid)
            .is_some_and(|s| s.contains(&city_id));
        let monster_id = Self::discover_monster_id(city_id);
        DtoValue::map([
            ("city_id", DtoValue::from(city_id)),
            ("cur_hp", DtoValue::from(10_000i64)),
            ("max_hp", DtoValue::from(10_000i64)),
            ("monster_id", DtoValue::from(monster_id)),
            ("attack_times", DtoValue::from(0u32)),
            ("kill_num", DtoValue::from(0u32)),
            ("is_pass", DtoValue::from(u32::from(is_pass))),
            ("have_first_reward", DtoValue::from(u32::from(is_pass))),
        ])
    }

    pub fn attack(
        &mut self,
        player: &PlayerState,
        city_id: u32,
        copy_engine: &mut CopyCampaignEngine,
    ) -> Result<DtoValue, &'static str> {
        if city_id == 0 {
            return Err("invalid_city");
        }
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(96_000_001, 1_010_111, 0, player.level.max(1))];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, &format!("Thủ Quân_{city_id}"), player.level.max(1), 0, 5_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let mut dto = sim.server_attack_dto.clone();
        let dmg = (player.fight_force() / 10).max(1_000);
        if let DtoValue::Map(ref mut m) = dto {
            m.insert("damage".to_owned(), DtoValue::from(dmg));
        }
        copy_engine.record_battle(sim);
        Ok(dto)
    }

    pub fn pass(
        &mut self,
        player: &mut PlayerState,
        city_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if city_id == 0 {
            return Err("invalid_city");
        }
        let pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(20_000)], now_ts)?;
        self.passed_cities.entry(player.uid).or_default().insert(city_id);
        let monster_id = Self::discover_monster_id(city_id);
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                (
                    "new",
                    DtoValue::map([
                        ("cur_hp", DtoValue::from(10_000i64)),
                        ("monster_id", DtoValue::from(monster_id)),
                    ]),
                ),
            ]),
            pushes,
        ))
    }

    pub fn patrol(&mut self, uid: u64, city_id: u32, now_ts: u64) -> Result<DtoValue, &'static str> {
        if city_id == 0 {
            return Err("invalid_city");
        }
        self.patrolling_cities.insert((uid, city_id), now_ts);
        Ok(DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("city_id", DtoValue::from(city_id)),
            ("start_time", DtoValue::from(now_ts)),
        ]))
    }

    pub fn receive_patrol_reward(
        &mut self,
        player: &mut PlayerState,
        city_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !self.patrolling_cities.contains_key(&(player.uid, city_id)) {
            return Err("not_patrolling");
        }
        let rewards = [
            RewardEntry::Gold(30),
            RewardEntry::Item { tid: 17002, qty: 2 },
        ];
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.patrolling_cities.remove(&(player.uid, city_id));
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("drop", build_copy_drop_dto(&rewards)),
            ]),
            pushes,
        ))
    }
}

#[derive(Debug, Clone, Default)]
struct BossRushState {
    win_chapter: u32,
    defeat_num: u32,
    buy_num: u32,
    cleared_ids: BTreeSet<u32>,
}

fn build_boss_rush_va_copy(cleared: &BTreeSet<u32>, label: &str) -> DtoValue {
    let mut va_copy = BTreeMap::new();
    for id in 1..=10u32 {
        let max_hp = i64::from(id) * 50_000;
        let cur_hp = if cleared.contains(&id) { 0 } else { max_hp };
        va_copy.insert(
            id.to_string(),
            DtoValue::map([
                ("va_curhp", DtoValue::map([("1", DtoValue::from(cur_hp))])),
                ("va_maxhp", DtoValue::map([("1", DtoValue::from(max_hp))])),
                (
                    "va_player_extra",
                    DtoValue::map([
                        ("name", DtoValue::from(format!("{label}_{id}"))),
                        ("quality", DtoValue::from(6u32)),
                        ("fight_force", DtoValue::from(u64::from(id) * 50_000)),
                    ]),
                ),
            ]),
        );
    }
    DtoValue::Map(va_copy)
}

/// Devil Copy Engine (`DevilCopyData.lua`, `DevilCopyProxy.lua`, `devil/devil_copy.json` IDs `1..=10`).
#[derive(Debug, Clone, Default)]
pub struct DevilCopyEngine {
    states: BTreeMap<u64, BossRushState>,
}

impl DevilCopyEngine {
    pub fn get_login_info(&mut self, uid: u64) -> DtoValue {
        let st = self.states.entry(uid).or_default();
        DtoValue::map([
            ("win_chapter", DtoValue::from(st.win_chapter)),
            ("defeat_num", DtoValue::from(st.defeat_num)),
            ("buy_num", DtoValue::from(st.buy_num)),
        ])
    }

    pub fn get_info(&mut self, uid: u64) -> DtoValue {
        let st = self.states.entry(uid).or_default();
        DtoValue::map([
            ("win_chapter", DtoValue::from(st.win_chapter)),
            ("defeat_num", DtoValue::from(st.defeat_num)),
            ("buy_num", DtoValue::from(st.buy_num)),
            (
                "va_copy",
                build_boss_rush_va_copy(&st.cleared_ids, "MaHoaThuLinh"),
            ),
        ])
    }

    pub fn get_copy(&self, stage_id: u32) -> DtoValue {
        DtoValue::map([(
            "va_team",
            DtoValue::map([
                ("name", DtoValue::from(format!("MaHoaThuLinh_{stage_id}"))),
                ("quality", DtoValue::from(6u32)),
                ("fight_force", DtoValue::from(u64::from(stage_id.max(1)) * 50_000)),
            ]),
        )])
    }

    pub fn attack(
        &mut self,
        player: &PlayerState,
        stage_id: u32,
        copy_engine: &mut CopyCampaignEngine,
    ) -> Result<DtoValue, &'static str> {
        if !(1..=10).contains(&stage_id) {
            return Err("invalid_devil_stage");
        }
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(97_000_001, 600_101, 0, stage_id * 10)];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, "Ma Hóa Cường Đạo", stage_id * 10, 0, 50_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let dto = sim.server_attack_dto.clone();
        copy_engine.record_battle(sim);
        Ok(dto)
    }

    pub fn pass(
        &mut self,
        player: &mut PlayerState,
        stage_id: u32,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(1..=10).contains(&stage_id) {
            return Err("invalid_devil_stage");
        }
        {
            let st = self.states.entry(player.uid).or_default();
            if st.cleared_ids.contains(&stage_id) {
                return Err("stage_already_cleared");
            }
            if st.defeat_num >= 3u32.saturating_add(st.buy_num) {
                return Err("attack_limit_reached");
            }
        }
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(97_000_002, 600_101, 0, stage_id)];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, "Ma Hóa Cường Đạo", stage_id, 0, 5_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let won = sim.is_win;
        let report_blob = sim.to_amf3_report_bytes();

        if !won {
            copy_engine.record_battle(sim);
            let st = self.states.entry(player.uid).or_default();
            st.defeat_num = st.defeat_num.saturating_add(1);
            return Ok((
                DtoValue::map([
                    ("battle_result", DtoValue::from(2u32)),
                    ("va_copy", DtoValue::Map(BTreeMap::new())),
                    ("fightReport", DtoValue::Bytes(report_blob)),
                ]),
                Vec::new(),
            ));
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Item {
                tid: 19090,
                qty: 10 * stage_id,
            }],
            now_ts,
        )?;
        copy_engine.record_battle(sim);
        let st = self.states.entry(player.uid).or_default();
        st.cleared_ids.insert(stage_id);
        if stage_id == 10 && st.win_chapter < 4 {
            st.win_chapter += 1;
            if st.win_chapter < 4 {
                st.cleared_ids.clear();
            }
        }
        let pass_copy_reward = DtoValue::array([
            DtoValue::array([
                DtoValue::from(64u32),
                DtoValue::from(0u32),
                DtoValue::from(150u32 * stage_id),
            ]),
            DtoValue::array([
                DtoValue::from(4u32),
                DtoValue::from(19090u32),
                DtoValue::from(10u32 * stage_id),
            ]),
        ]);
        Ok((
            DtoValue::map([
                ("battle_result", DtoValue::from(1u32)),
                ("va_curhp", DtoValue::map([("1", DtoValue::from(0i64))])),
                ("va_copy", DtoValue::Map(BTreeMap::new())),
                ("passCopyReward", pass_copy_reward),
                ("fightReport", DtoValue::Bytes(report_blob)),
            ]),
            pushes,
        ))
    }

    pub fn buy_attack_times(
        &mut self,
        player: &mut PlayerState,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if count == 0 {
            return Err("invalid_count");
        }
        let cost = i64::from(count).checked_mul(20).ok_or("price_overflow")?;
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        let cur_buy = self.states.get(&player.uid).map_or(0, |s| s.buy_num);
        let new_buy = cur_buy.checked_add(count).ok_or("buy_limit_reached")?;
        player.gold -= cost;
        self.states.entry(player.uid).or_default().buy_num = new_buy;
        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((DtoValue::from("ok"), pushes))
    }
}

/// Soaring Copy Engine (`SoaringCopyData.lua`, `SoaringCopyProxy.lua`, `soaring/soaring_copy.json` IDs `1..=10`).
#[derive(Debug, Clone, Default)]
pub struct SoaringCopyEngine {
    states: BTreeMap<u64, BossRushState>,
}

impl SoaringCopyEngine {
    pub fn get_login_info(&mut self, uid: u64) -> DtoValue {
        let st = self.states.entry(uid).or_default();
        DtoValue::map([
            ("win_chapter", DtoValue::from(st.win_chapter)),
            ("defeat_num", DtoValue::from(st.defeat_num)),
            ("buy_num", DtoValue::from(st.buy_num)),
        ])
    }

    pub fn get_info(&mut self, uid: u64) -> DtoValue {
        let st = self.states.entry(uid).or_default();
        DtoValue::map([
            ("win_chapter", DtoValue::from(st.win_chapter)),
            ("defeat_num", DtoValue::from(st.defeat_num)),
            ("buy_num", DtoValue::from(st.buy_num)),
            (
                "va_copy",
                build_boss_rush_va_copy(&st.cleared_ids, "TienGioiThuLinh"),
            ),
        ])
    }

    pub fn get_copy(&self, stage_id: u32) -> DtoValue {
        DtoValue::map([(
            "va_team",
            DtoValue::map([
                ("name", DtoValue::from(format!("Lạc Tiên Nữ_{stage_id}"))),
                ("quality", DtoValue::from(6u32)),
                ("fight_force", DtoValue::from(u64::from(stage_id.max(1)) * 60_000)),
            ]),
        )])
    }

    pub fn attack(
        &mut self,
        player: &PlayerState,
        stage_id: u32,
        copy_engine: &mut CopyCampaignEngine,
    ) -> Result<DtoValue, &'static str> {
        if !(1..=10).contains(&stage_id) {
            return Err("invalid_soaring_stage");
        }
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(98_000_001, 600_102, 0, stage_id * 10)];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, "Lạc Tiên Nữ", stage_id * 10, 0, 60_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let dto = sim.server_attack_dto.clone();
        copy_engine.record_battle(sim);
        Ok(dto)
    }

    pub fn pass(
        &mut self,
        player: &mut PlayerState,
        stage_id: u32,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(1..=10).contains(&stage_id) {
            return Err("invalid_soaring_stage");
        }
        {
            let st = self.states.entry(player.uid).or_default();
            if st.cleared_ids.contains(&stage_id) {
                return Err("stage_already_cleared");
            }
            if st.defeat_num >= 3u32.saturating_add(st.buy_num) {
                return Err("attack_limit_reached");
            }
        }
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(98_000_002, 600_102, 0, stage_id)];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(0, "Lạc Tiên Nữ", stage_id, 0, 6_000, 0);
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let won = sim.is_win;
        let report_blob = sim.to_amf3_report_bytes();

        if !won {
            copy_engine.record_battle(sim);
            let st = self.states.entry(player.uid).or_default();
            st.defeat_num = st.defeat_num.saturating_add(1);
            return Ok((
                DtoValue::map([
                    ("battle_result", DtoValue::from(2u32)),
                    ("va_copy", DtoValue::Map(BTreeMap::new())),
                    ("fightReport", DtoValue::Bytes(report_blob)),
                ]),
                Vec::new(),
            ));
        }
        let pushes = grant_rewards_to_player(player, &[RewardEntry::Copper(30_000)], now_ts)?;
        copy_engine.record_battle(sim);
        let st = self.states.entry(player.uid).or_default();
        st.cleared_ids.insert(stage_id);
        if stage_id == 10 && st.win_chapter < 4 {
            st.win_chapter += 1;
            if st.win_chapter < 4 {
                st.cleared_ids.clear();
            }
        }
        let pass_copy_reward = DtoValue::array([
            DtoValue::array([
                DtoValue::from(78u32),
                DtoValue::from(0u32),
                DtoValue::from(300u32 * stage_id),
            ]),
            DtoValue::array([
                DtoValue::from(106u32),
                DtoValue::from(0u32),
                DtoValue::from(100u32 * stage_id),
            ]),
        ]);
        Ok((
            DtoValue::map([
                ("battle_result", DtoValue::from(1u32)),
                ("va_curhp", DtoValue::map([("1", DtoValue::from(0i64))])),
                ("va_copy", DtoValue::Map(BTreeMap::new())),
                ("passCopyReward", pass_copy_reward),
                ("fightReport", DtoValue::Bytes(report_blob)),
            ]),
            pushes,
        ))
    }

    pub fn buy_attack_times(
        &mut self,
        player: &mut PlayerState,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if count == 0 {
            return Err("invalid_count");
        }
        let cost = i64::from(count).checked_mul(20).ok_or("price_overflow")?;
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        let cur_buy = self.states.get(&player.uid).map_or(0, |s| s.buy_num);
        let new_buy = cur_buy.checked_add(count).ok_or("buy_limit_reached")?;
        player.gold -= cost;
        self.states.entry(player.uid).or_default().buy_num = new_buy;
        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((DtoValue::from("ok"), pushes))
    }
}

// ============================================================================
// Section 3: PvP Arena (`arena.*` & `timeMachineArena.*`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct ArenaCompetitor {
    pub uid: u64,
    pub uname: String,
    pub level: u32,
    pub fight_force: u64,
    pub position: u32,
    pub is_npc: bool,
    pub utid: u32,
    pub lead_htid: u32,
}

impl ArenaCompetitor {
    pub fn protagonist_utid(&self) -> u32 {
        normalize_protagonist_utid(self.utid, self.uid)
    }

    pub fn to_dto(&self) -> DtoValue {
        DtoValue::map([
            ("uid", DtoValue::from(self.uid)),
            ("uname", DtoValue::from(self.uname.as_str())),
            ("utid", DtoValue::from(self.protagonist_utid())),
            ("htid", DtoValue::from(self.lead_htid.max(1))),
            ("level", DtoValue::from(self.level)),
            ("quality", DtoValue::from(4u32)),
            ("dress_id", DtoValue::from(0u32)),
            ("fight_force", DtoValue::from(self.fight_force)),
            ("position", DtoValue::from(self.position)),
            ("teamId", DtoValue::from(if self.is_npc { self.position } else { 0 })),
        ])
    }
}

#[derive(Debug, Clone)]
pub struct ArenaEngine {
    ladder: BTreeMap<u32, ArenaCompetitor>,
    uid_to_pos: BTreeMap<u64, u32>,
    history_min_pos: BTreeMap<u64, u32>,
    attacks_used: BTreeMap<u64, u32>,
    attacks_bought: BTreeMap<u64, u32>,
    wins_today: BTreeMap<u64, u32>,
    claimed_num_rewards: BTreeMap<u64, BTreeSet<u32>>,
    last_reward_time: BTreeMap<u64, u64>,
    tm_atk_num: BTreeMap<u64, u32>,
    tm_rec_day: BTreeMap<u64, u32>,
    tm_rec_challenge: BTreeMap<u64, u32>,
    tm_defend_num: BTreeMap<u64, u32>,
    tm_last_match_refresh: BTreeMap<u64, u64>,
    tm_claimed_rank_days: BTreeMap<u64, BTreeSet<u64>>,
}

impl Default for ArenaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ArenaEngine {
    /// Matches `arena.db` (`arena_config.begin_times = 20`, `arena_config.buy_times = 5`).
    pub const BASE_DAILY_LIMIT: u32 = 20;
    pub const BUY_TIMES_PER_PACK: u32 = 5;

    const GUARD_HTIDS: [u32; 15] = [
        401, 201, 101, 301, 204, 106, 312, 406, 107, 207, 304, 403, 116, 314, 310,
    ];

    pub fn new() -> Self {
        let mut ladder = BTreeMap::new();
        let mut uid_to_pos = BTreeMap::new();
        for pos in 1..=15u32 {
            let npc_uid = u64::from(pos);
            let lead_htid = Self::GUARD_HTIDS[(pos - 1) as usize];
            let comp = ArenaCompetitor {
                uid: npc_uid,
                uname: format!("ArenaGuard_{pos}"),
                level: 10 + pos * 2,
                fight_force: 3_000 + u64::from(16 - pos) * 1_200,
                position: pos,
                is_npc: true,
                utid: 1 + (npc_uid % 2) as u32,
                lead_htid,
            };
            ladder.insert(pos, comp);
            uid_to_pos.insert(npc_uid, pos);
        }
        Self {
            ladder,
            uid_to_pos,
            history_min_pos: BTreeMap::new(),
            attacks_used: BTreeMap::new(),
            attacks_bought: BTreeMap::new(),
            wins_today: BTreeMap::new(),
            claimed_num_rewards: BTreeMap::new(),
            last_reward_time: BTreeMap::new(),
            tm_atk_num: BTreeMap::new(),
            tm_rec_day: BTreeMap::new(),
            tm_rec_challenge: BTreeMap::new(),
            tm_defend_num: BTreeMap::new(),
            tm_last_match_refresh: BTreeMap::new(),
            tm_claimed_rank_days: BTreeMap::new(),
        }
    }

    fn resolve_player_lead_htid(player: &PlayerState) -> u32 {
        player
            .roster
            .formation
            .iter()
            .copied()
            .find(|&hid| hid != 0)
            .and_then(|hid| player.roster.heroes.get(&hid))
            .map(|h| h.htid)
            .filter(|&htid| htid > 0)
            .unwrap_or_else(|| player.utid.max(1))
    }

    /// Replaces the default NPC ladder with real snapshot competitors `(uid, uname, level, fight_force, position)`.
    pub fn seed_competitors(&mut self, entries: Vec<(u64, String, u32, u64, u32)>) {
        let expanded = entries
            .into_iter()
            .map(|(uid, uname, level, fight_force, position)| {
                let fallback_htid =
                    Self::GUARD_HTIDS[((position.max(1) - 1) as usize) % Self::GUARD_HTIDS.len()];
                (uid, uname, level, fight_force, position, fallback_htid)
            })
            .collect();
        self.seed_competitors_with_htid(expanded);
    }

    /// Replaces the default NPC ladder with real snapshot competitors including `lead_htid`.
    pub fn seed_competitors_with_htid(&mut self, entries: Vec<(u64, String, u32, u64, u32, u32)>) {
        if entries.is_empty() {
            return;
        }
        self.ladder.clear();
        self.uid_to_pos.clear();
        for (uid, uname, level, fight_force, position, lead_htid) in entries {
            if position == 0 {
                continue;
            }
            let resolved_htid = if is_valid_hero_template_id(lead_htid) {
                lead_htid
            } else {
                Self::GUARD_HTIDS[((position - 1) as usize) % Self::GUARD_HTIDS.len()]
            };
            let comp = ArenaCompetitor {
                uid,
                uname,
                level: level.max(1),
                fight_force,
                position,
                is_npc: true,
                utid: normalize_protagonist_utid(lead_htid, uid),
                lead_htid: resolved_htid,
            };
            self.ladder.insert(position, comp);
            self.uid_to_pos.insert(uid, position);
        }
    }

    pub fn ensure_registered(&mut self, player: &PlayerState) -> u32 {
        let lead_htid = Self::resolve_player_lead_htid(player);
        let utid = normalize_protagonist_utid(player.utid, player.uid);
        if let Some(&pos) = self.uid_to_pos.get(&player.uid) {
            if let Some(entry) = self.ladder.get_mut(&pos) {
                entry.uname = player.uname.clone();
                entry.level = player.level;
                entry.fight_force = player.fight_force();
                entry.utid = utid;
                entry.lead_htid = lead_htid;
            }
            self.history_min_pos
                .entry(player.uid)
                .and_modify(|m| *m = (*m).min(pos))
                .or_insert(pos);
            return pos;
        }
        let next_pos = self.ladder.keys().copied().max().unwrap_or(0) + 1;
        let comp = ArenaCompetitor {
            uid: player.uid,
            uname: player.uname.clone(),
            level: player.level,
            fight_force: player.fight_force(),
            position: next_pos,
            is_npc: false,
            utid,
            lead_htid,
        };
        self.ladder.insert(next_pos, comp);
        self.uid_to_pos.insert(player.uid, next_pos);
        self.history_min_pos.insert(player.uid, next_pos);
        next_pos
    }

    fn top10_and_opponents(&self, my_pos: u32) -> (Vec<DtoValue>, Vec<DtoValue>) {
        let top10: Vec<DtoValue> = self
            .ladder
            .range(1..=10)
            .map(|(_, c)| c.to_dto())
            .collect();
        let start = my_pos.saturating_sub(4).max(1);
        let end = (my_pos + 2).max(start);
        let opponents: Vec<DtoValue> = self
            .ladder
            .range(start..=end)
            .map(|(_, c)| c.to_dto())
            .collect();
        (top10, opponents)
    }

    fn build_flop_draw_dto() -> DtoValue {
        DtoValue::map([
            ("real", DtoValue::map([("copper", DtoValue::from(5_000i64))])),
            ("show1", DtoValue::map([("gold", DtoValue::from(10i64))])),
            ("show2", DtoValue::map([("soul", DtoValue::from(50u64))])),
        ])
    }

    /// Returns `arena.enterArena` / `arena.getBaseData` / `arena.getArenaInfo` with `reward_time`
    /// in both root and `res` so `ArenaProxy:fetchReward()` (`ArenaProxy.lua:226`) never crashes!
    pub fn enter_arena(&mut self, player: &PlayerState) -> DtoValue {
        self.enter_arena_at(player, 0)
    }

    pub fn enter_arena_at(&mut self, player: &PlayerState, now_ts: u64) -> DtoValue {
        let my_pos = self.ensure_registered(player);
        let hist_min = self
            .history_min_pos
            .get(&player.uid)
            .copied()
            .unwrap_or(my_pos);
        let (top10, opponents) = self.top10_and_opponents(my_pos);
        let used = self.attacks_used.get(&player.uid).copied().unwrap_or(0);
        let bought = self.attacks_bought.get(&player.uid).copied().unwrap_or(0);
        let wins = self.wins_today.get(&player.uid).copied().unwrap_or(0);
        let reward_time = {
            let entry = self.last_reward_time.entry(player.uid).or_insert(now_ts);
            if *entry == 0 && now_ts > 0 {
                *entry = now_ts;
            }
            *entry
        };
        let num_reward: Vec<DtoValue> = self
            .claimed_num_rewards
            .get(&player.uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();

        DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("is_have_challeged", DtoValue::from(u32::from(used > 0))),
            ("position", DtoValue::from(my_pos)),
            ("history_min_position", DtoValue::from(hist_min)),
            ("attack_num", DtoValue::from(used)),
            ("buy_num", DtoValue::from(bought)),
            ("win_num", DtoValue::from(wins)),
            ("reward_time", DtoValue::from(reward_time)),
            ("num_reward", DtoValue::Array(num_reward)),
            (
                "res",
                DtoValue::map([
                    ("position", DtoValue::from(my_pos)),
                    ("history_min_position", DtoValue::from(hist_min)),
                    ("attack_num", DtoValue::from(used)),
                    ("buy_num", DtoValue::from(bought)),
                    ("win_num", DtoValue::from(wins)),
                    ("reward_time", DtoValue::from(reward_time)),
                    ("my_fightCD", DtoValue::from(0u32)),
                    ("reset_cdnum", DtoValue::from(0u32)),
                    ("refresh_num", DtoValue::from(0u32)),
                    ("top10", DtoValue::Array(top10)),
                    ("opponents", DtoValue::Array(opponents)),
                ]),
            ),
        ])
    }

    pub fn get_arena_info(&mut self, player: &PlayerState) -> DtoValue {
        self.enter_arena(player)
    }

    pub fn get_arena_info_at(&mut self, player: &PlayerState, now_ts: u64) -> DtoValue {
        self.enter_arena_at(player, now_ts)
    }

    pub fn get_rank_list(&self) -> DtoValue {
        DtoValue::Array(self.ladder.range(1..=50).map(|(_, c)| c.to_dto()).collect())
    }

    pub fn refresh_player_list(&mut self, player: &PlayerState) -> DtoValue {
        let my_pos = self.ensure_registered(player);
        let (top10, opponents) = self.top10_and_opponents(my_pos);
        DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("position", DtoValue::from(my_pos)),
            ("top10", DtoValue::Array(top10)),
            ("opponents", DtoValue::Array(opponents)),
        ])
    }

    /// Executes `arena.challenge`, swapping ranks on win and returning `brid`, `top10`, `opponents`,
    /// `draw` / `flop` (3-card flop), `reward`, `serverData`, and `battleRecord` / `fightRet`!
    #[allow(clippy::type_complexity)]
    pub fn challenge(
        &mut self,
        player: &mut PlayerState,
        target_pos: u32,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>, Vec<(u64, PushPacket)>), &'static str> {
        let my_pos = self.ensure_registered(player);
        if my_pos == target_pos {
            return Err("position_err");
        }
        let Some(defender) = self.ladder.get(&target_pos).cloned() else {
            return Err("opponents_err");
        };
        let used = self.attacks_used.get(&player.uid).copied().unwrap_or(0);
        let bought = self.attacks_bought.get(&player.uid).copied().unwrap_or(0);
        let max_today =
            Self::BASE_DAILY_LIMIT.saturating_add(bought.saturating_mul(Self::BUY_TIMES_PER_PACK));
        if used >= max_today {
            return Err("attack_limit_reached");
        }

        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let def_htid = if defender.lead_htid > 0 {
            defender.lead_htid
        } else {
            310
        };
        let t2 = vec![CombatUnit::monster(
            defender.uid.max(800_001),
            def_htid,
            0,
            defender.level,
        )];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto_with_utid(
            defender.uid,
            &defender.uname,
            defender.protagonist_utid(),
            defender.level,
            0,
            defender.fight_force,
            0,
        );
        let sim = simulate_battle(brid, true, &t1, &t2, u1, u2, &[]);
        let report_blob = sim.to_amf3_report_bytes();
        let server_data_dto = sim.server_attack_dto.clone();
        let won = sim.is_win;

        let coin_gain = if won { 50u64 } else { 25u64 };
        let rewards = [RewardEntry::ArenaCoin(coin_gain), RewardEntry::Copper(5_000)];
        let self_pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        copy_engine.record_battle(sim);

        *self.attacks_used.entry(player.uid).or_insert(0) += 1;
        if won {
            *self.wins_today.entry(player.uid).or_insert(0) += 1;
        }

        let mut peer_pushes = Vec::new();
        let mut new_pos = my_pos;
        if won && target_pos < my_pos {
            new_pos = target_pos;
            let mut my_entry = self.ladder.remove(&my_pos).unwrap();
            let mut def_entry = self.ladder.remove(&target_pos).unwrap();
            my_entry.position = target_pos;
            def_entry.position = my_pos;
            self.uid_to_pos.insert(player.uid, target_pos);
            self.uid_to_pos.insert(def_entry.uid, my_pos);
            self.history_min_pos
                .entry(player.uid)
                .and_modify(|m| *m = (*m).min(target_pos))
                .or_insert(target_pos);
            let def_uid = def_entry.uid;
            let def_is_npc = def_entry.is_npc;
            self.ladder.insert(target_pos, my_entry);
            self.ladder.insert(my_pos, def_entry);

            if !def_is_npc {
                let (def_top10, def_opps) = self.top10_and_opponents(my_pos);
                peer_pushes.push((
                    def_uid,
                    PushPacket::new(
                        push::ARENA_DATA_REFRESH,
                        DtoValue::map([
                            ("position", DtoValue::from(my_pos)),
                            ("top10", DtoValue::Array(def_top10)),
                            ("opponents", DtoValue::Array(def_opps)),
                        ]),
                        now_ts,
                    ),
                ));
            }
        }

        let (top10, opponents) = self.top10_and_opponents(new_pos);
        let draw = Self::build_flop_draw_dto();

        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("brid", DtoValue::from(brid)),
            ("result", DtoValue::from(if won { 1u32 } else { 0u32 })),
            ("position", DtoValue::from(new_pos)),
            ("rank", DtoValue::from(new_pos)),
            ("rank_change", DtoValue::from(my_pos.saturating_sub(new_pos))),
            ("oppo_fight_force", DtoValue::from(defender.fight_force)),
            ("top10", DtoValue::Array(top10)),
            ("opponents", DtoValue::Array(opponents)),
            ("draw", draw.clone()),
            ("flop", draw),
            ("reward", build_copy_drop_dto(&rewards)),
            ("serverData", server_data_dto),
            ("battleRecord", DtoValue::Bytes(report_blob.clone())),
            ("fightRet", DtoValue::Bytes(report_blob)),
        ]);
        Ok((ret, self_pushes, peer_pushes))
    }

    /// Executes `arena.quickChallenge` / sweep (`ArenaProxy:onQuickChallenge` at `ArenaProxy.lua:137-166`),
    /// returning `{ ret = "ok", res = { result = 1, draw = ... }, rounds = [...] }`!
    pub fn sweep(
        &mut self,
        player: &mut PlayerState,
        target_pos: u32,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let my_pos = self.ensure_registered(player);
        if my_pos == target_pos {
            return Err("position_err");
        }
        if !self.ladder.contains_key(&target_pos) {
            return Err("opponents_err");
        }
        if count == 0 {
            return Err("invalid_sweep_count");
        }
        let n = count.clamp(1, 5);
        let used = self.attacks_used.get(&player.uid).copied().unwrap_or(0);
        let bought = self.attacks_bought.get(&player.uid).copied().unwrap_or(0);
        let max_today =
            Self::BASE_DAILY_LIMIT.saturating_add(bought.saturating_mul(Self::BUY_TIMES_PER_PACK));
        if used.saturating_add(n) > max_today {
            return Err("attack_limit_reached");
        }
        let draw = Self::build_flop_draw_dto();
        let mut rounds = Vec::with_capacity(n as usize);
        for _ in 0..n {
            rounds.push(DtoValue::map([
                ("result", DtoValue::from(1u32)),
                ("draw", draw.clone()),
            ]));
        }
        let rewards = [
            RewardEntry::ArenaCoin(50 * u64::from(n)),
            RewardEntry::Copper(5_000 * i64::from(n)),
        ];
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        *self.attacks_used.entry(player.uid).or_insert(0) = used + n;
        *self.wins_today.entry(player.uid).or_insert(0) =
            self.wins_today.get(&player.uid).copied().unwrap_or(0).saturating_add(n);
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            (
                "res",
                DtoValue::map([
                    ("result", DtoValue::from(1u32)),
                    ("draw", draw),
                    ("rounds", DtoValue::Array(rounds.clone())),
                ]),
            ),
            ("rounds", DtoValue::Array(rounds)),
        ]);
        Ok((ret, pushes))
    }

    /// Buys extra Arena challenge attempts (`arena.buyChallengeTimes`), syncing `self.attacks_bought`!
    pub fn buy_atk_num(
        &mut self,
        player: &mut PlayerState,
        count: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if count == 0 {
            return Err("invalid_count");
        }
        let cost = i64::from(count).checked_mul(20).ok_or("price_overflow")?;
        if player.gold < cost {
            return Err("not_enough_gold");
        }
        let cur_bought = self.attacks_bought.get(&player.uid).copied().unwrap_or(0);
        let new_bought = cur_bought.checked_add(count).ok_or("buy_limit_reached")?;
        player.gold -= cost;
        self.attacks_bought.insert(player.uid, new_bought);
        let pushes = vec![PlayerState::build_user_update_push(
            [("gold", DtoValue::from(player.gold))],
            now_ts,
        )];
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("buy_num", DtoValue::from(new_bought)),
            ]),
            pushes,
        ))
    }

    /// Claims daily rank reward (`arena.fetchReward`, `ArenaProxy:onFetchReward`).
    pub fn receive_rank_reward(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let my_pos = self.ensure_registered(player);
        let coin_amt = (300u64).saturating_sub(u64::from(my_pos) * 5).max(50);
        let gold_amt = if my_pos <= 10 { 100i64 } else { 30i64 };
        let rewards = [
            RewardEntry::ArenaCoin(coin_amt),
            RewardEntry::Gold(gold_amt),
            RewardEntry::Copper(50_000),
        ];
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.last_reward_time.insert(player.uid, now_ts);
        let reward_triplets = DtoValue::Array(
            rewards
                .iter()
                .copied()
                .map(RewardEntry::to_triplet_dto)
                .collect(),
        );
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("reward_time", DtoValue::from(now_ts)),
                ("rewards", reward_triplets),
            ]),
            pushes,
        ))
    }

    /// Claims challenge-count milestone box (`arena.fetchChallengeNumReward`).
    pub fn fetch_challenge_num_reward(
        &mut self,
        player: &mut PlayerState,
        reward_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if reward_id == 0 {
            return Err("invalid_reward_id");
        }
        if self
            .claimed_num_rewards
            .get(&player.uid)
            .is_some_and(|s| s.contains(&reward_id))
        {
            return Err("already_claimed");
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::ArenaCoin(100), RewardEntry::Copper(20_000)],
            now_ts,
        )?;
        self.claimed_num_rewards
            .entry(player.uid)
            .or_default()
            .insert(reward_id);
        Ok((DtoValue::map([("ret", DtoValue::from("ok"))]), pushes))
    }

    // --- Time Machine Arena (`timeMachineArena.*`, `TmArenaData.lua` & `TmArenaProxy.lua`) ---

    pub fn tm_get_info(&mut self, player: &PlayerState) -> DtoValue {
        self.tm_get_info_with_time(player, 1_700_000_000)
    }

    pub fn tm_get_info_with_time(&mut self, player: &PlayerState, now_ts: u64) -> DtoValue {
        let _ = self.ensure_registered(player);
        let server_num = parse_server_id_num(&player.server_id);
        let top_info: Vec<DtoValue> = self
            .ladder
            .range(1..=3)
            .map(|(&rank, c)| {
                DtoValue::map([
                    ("rank", DtoValue::from(rank)),
                    ("server_id", DtoValue::from(server_num)),
                    ("uid", DtoValue::from(c.uid)),
                    ("pid", DtoValue::from(format!("pid_{}", c.uid))),
                    ("utid", DtoValue::from(c.protagonist_utid())),
                    ("uname", DtoValue::from(c.uname.as_str())),
                    ("level", DtoValue::from(c.level)),
                    ("fight_force", DtoValue::from(c.fight_force)),
                    ("avatar_id", DtoValue::from(c.lead_htid.max(1))),
                    ("quality", DtoValue::from(5u32)),
                    ("title_id", DtoValue::from(0u32)),
                    ("guild_name", DtoValue::from("")),
                ])
            })
            .collect();
        let atk_num = self.tm_atk_num.get(&player.uid).copied().unwrap_or(0);
        let is_rec_day = self.tm_rec_day.get(&player.uid).copied().unwrap_or(0);
        let is_rec_clg = self
            .tm_rec_challenge
            .get(&player.uid)
            .copied()
            .unwrap_or(0);
        let rank_info = self.tm_rank_history_entries(player.uid, now_ts);

        DtoValue::map([
            ("err", DtoValue::from("ok")),
            ("atkNum", DtoValue::from(atk_num)),
            ("curStage", DtoValue::from(1u32)),
            ("isRecDay", DtoValue::from(is_rec_day)),
            ("isRecChallenge", DtoValue::from(is_rec_clg)),
            ("rankInfo", DtoValue::Array(rank_info)),
            ("topInfo", DtoValue::Array(top_info)),
        ])
    }

    fn tm_rank_history_entries(&self, uid: u64, now_ts: u64) -> Vec<DtoValue> {
        let atk = self.tm_atk_num.get(&uid).copied().unwrap_or(0);
        let defend = self.tm_defend_num.get(&uid).copied().unwrap_or(0);
        let claimed_days = self.tm_claimed_rank_days.get(&uid);
        let yesterday_ts = (now_ts / 86_400).saturating_sub(1) * 86_400;
        if atk > 0 || defend > 0 || claimed_days.is_some_and(|s| !s.is_empty()) {
            let claimed = claimed_days.is_some_and(|s| s.contains(&yesterday_ts));
            let rank = self.uid_to_pos.get(&uid).copied().unwrap_or(1).max(1);
            vec![DtoValue::map([
                ("activityDay", DtoValue::from(yesterday_ts)),
                ("defendNum", DtoValue::from(defend)),
                ("rank", DtoValue::from(rank)),
                ("teamType", DtoValue::from(1u32)),
                ("isRewardRec", DtoValue::from(claimed)),
            ])]
        } else {
            Vec::new()
        }
    }

    /// Returns `timeMachineArena.match` / `timeMachineArena.refreshMatchPlayer` (`TmArenaProxy.lua:152-166`).
    pub fn tm_match(
        &mut self,
        player: &PlayerState,
        force_refresh: bool,
        now_ts: u64,
    ) -> DtoValue {
        let _ = self.ensure_registered(player);
        let server_num = parse_server_id_num(&player.server_id);
        let in_cd = if force_refresh {
            if let Some(&last) = self.tm_last_match_refresh.get(&player.uid) {
                now_ts.saturating_sub(last) < 3
            } else {
                false
            }
        } else {
            false
        };
        if force_refresh && !in_cd {
            self.tm_last_match_refresh.insert(player.uid, now_ts);
        }
        let player_info: Vec<DtoValue> = self
            .ladder
            .iter()
            .filter(|(_, c)| c.uid != player.uid)
            .take(4)
            .map(|(&rank, c)| {
                DtoValue::map([
                    ("rank", DtoValue::from(rank)),
                    ("server_id", DtoValue::from(server_num)),
                    ("uid", DtoValue::from(c.uid)),
                    ("pid", DtoValue::from(format!("pid_{}", c.uid))),
                    ("utid", DtoValue::from(c.protagonist_utid())),
                    ("uname", DtoValue::from(c.uname.as_str())),
                    ("level", DtoValue::from(c.level)),
                    ("fight_force", DtoValue::from(c.fight_force)),
                    ("avatar_id", DtoValue::from(c.lead_htid.max(1))),
                    ("quality", DtoValue::from(5u32)),
                    ("title_id", DtoValue::from(0u32)),
                    ("guild_name", DtoValue::from("")),
                ])
            })
            .collect();
        let atk_num = self.tm_atk_num.get(&player.uid).copied().unwrap_or(0);
        DtoValue::map([
            ("err", DtoValue::from(if in_cd { "incd" } else { "ok" })),
            ("atkNum", DtoValue::from(atk_num)),
            ("playerInfo", DtoValue::Array(player_info)),
        ])
    }

    fn resolve_tm_target(
        &self,
        target_pid_or_uid: &str,
        fallback_level: u32,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> (u64, String, u32, u64, u32, Vec<CombatUnit>) {
        let stripped = target_pid_or_uid
            .strip_prefix("pid_")
            .unwrap_or(target_pid_or_uid);
        let parsed_uid = stripped.parse::<u64>().ok();
        let real_target = parsed_uid
            .and_then(|id| all_players.get(&id))
            .or_else(|| {
                all_players
                    .values()
                    .find(|p| p.pid == target_pid_or_uid)
            });
        if let Some(other) = real_target {
            let units = extract_player_combat_units(other);
            return (
                other.uid,
                other.uname.clone(),
                other.level.max(1),
                other.fight_force(),
                Self::resolve_player_lead_htid(other),
                units,
            );
        }
        if let Some(id) = parsed_uid {
            if let Some(&pos) = self.uid_to_pos.get(&id) {
                if let Some(comp) = self.ladder.get(&pos) {
                    let units = vec![CombatUnit::monster(
                        890_000 + u64::from(pos % 200),
                        comp.lead_htid.max(1),
                        0,
                        comp.level.max(1),
                    )];
                    return (
                        comp.uid,
                        comp.uname.clone(),
                        comp.level.max(1),
                        comp.fight_force,
                        comp.lead_htid.max(1),
                        units,
                    );
                }
            }
        }
        if let Some(top) = self.ladder.get(&1) {
            let units = vec![CombatUnit::monster(
                890_001,
                top.lead_htid.max(1),
                0,
                top.level.max(1),
            )];
            return (
                top.uid,
                top.uname.clone(),
                top.level.max(1),
                top.fight_force,
                top.lead_htid.max(1),
                units,
            );
        }
        let lvl = fallback_level.max(1);
        (
            1,
            "Lôi Chủ Thời Không".to_owned(),
            lvl,
            8_000,
            401,
            vec![CombatUnit::monster(890_001, 401, 0, lvl)],
        )
    }

    /// Practice duel against matched player (`timeMachineArena.attackMatchPlayer`, `TmArenaProxy.lua:189-239`).
    pub fn tm_attack_match_player(
        &mut self,
        player: &mut PlayerState,
        target_pid: &str,
        all_players: &BTreeMap<u64, PlayerState>,
        copy_engine: &mut CopyCampaignEngine,
        _now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let (t_uid, t_name, t_level, t_fc, _t_htid, t2) =
            self.resolve_tm_target(target_pid, player.level, all_players);
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(t_uid, &t_name, t_level, 0, t_fc, 0);
        let sim = simulate_battle(brid, true, &t1, &t2, u1, u2, &[]);
        let report_blob = sim.to_amf3_report_bytes();
        let is_win = sim.is_win;
        copy_engine.record_battle(sim);

        Ok((
            DtoValue::map([
                ("err", DtoValue::from("ok")),
                ("isWin", DtoValue::from(is_win)),
                ("brid", DtoValue::from(brid)),
                ("battleRecord", DtoValue::Bytes(report_blob)),
            ]),
            Vec::new(),
        ))
    }

    /// Ranked defender challenge (`timeMachineArena.challengeWinner`, `TmArenaProxy.lua:267-317`).
    /// Grants `is_win_drop_free` (`4|10015|2000`) / `is_loss_drop_free` (`4|10015|1000`) for 2 free tries,
    /// then consumes `19186` x 1 per `timeMachine_challenge_config`.
    pub fn tm_challenge_winner(
        &mut self,
        player: &mut PlayerState,
        target_pid: &str,
        all_players: &BTreeMap<u64, PlayerState>,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let mut staged_player = player.clone();
        let mut pushes = Vec::new();
        let used = self.tm_atk_num.get(&staged_player.uid).copied().unwrap_or(0);
        if used >= 2 {
            if staged_player.bag.count_by_tid(19_186) == 0 {
                return Ok((
                    DtoValue::map([("err", DtoValue::from("no item"))]),
                    Vec::new(),
                ));
            }
            let deltas = staged_player.bag.consume_item(19_186, 1)?;
            if let Some(bp) = BagState::build_update_push(&deltas, now_ts) {
                pushes.push(bp);
            }
        }

        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(&staged_player);
        let (t_uid, t_name, t_level, t_fc, _t_htid, t2) =
            self.resolve_tm_target(target_pid, staged_player.level, all_players);
        let u1 = build_user_battle_dto(
            staged_player.uid,
            &staged_player.uname,
            staged_player.level,
            staged_player.vip,
            staged_player.fight_force(),
            staged_player.dress_id,
        );
        let u2 = build_user_battle_dto(t_uid, &t_name, t_level, 0, t_fc, 0);
        let sim = simulate_battle(brid, true, &t1, &t2, u1, u2, &[]);
        let report_blob = sim.to_amf3_report_bytes();
        let is_win = sim.is_win;

        let drop_qty = if is_win { 2_000 } else { 1_000 };
        pushes.extend(grant_rewards_to_player(
            &mut staged_player,
            &[
                RewardEntry::Item {
                    tid: 10_015,
                    qty: drop_qty,
                },
                RewardEntry::ArenaCoin(60),
            ],
            now_ts,
        )?);
        *player = staged_player;
        copy_engine.record_battle(sim);
        *self.tm_atk_num.entry(player.uid).or_insert(0) += 1;
        if is_win {
            *self.tm_defend_num.entry(player.uid).or_insert(0) += 1;
        }
        Ok((
            DtoValue::map([
                ("err", DtoValue::from("ok")),
                ("isWin", DtoValue::from(is_win)),
                ("brid", DtoValue::from(brid)),
                ("battleRecord", DtoValue::Bytes(report_blob)),
            ]),
            pushes,
        ))
    }

    pub fn tm_challenge(
        &mut self,
        player: &mut PlayerState,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(890_001, 401, 0, player.level.max(1))];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(1, "Lôi Chủ Thời Không", player.level.max(1), 0, 8_000, 0);
        let sim = simulate_battle(brid, true, &t1, &t2, u1, u2, &[]);
        let report_blob = sim.to_amf3_report_bytes();
        let is_win = sim.is_win;

        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::ArenaCoin(60), RewardEntry::Copper(10_000)],
            now_ts,
        )?;
        copy_engine.record_battle(sim);
        *self.tm_atk_num.entry(player.uid).or_insert(0) += 1;
        Ok((
            DtoValue::map([
                ("err", DtoValue::from("ok")),
                ("isWin", DtoValue::from(is_win)),
                ("brid", DtoValue::from(brid)),
                ("battleRecord", DtoValue::Bytes(report_blob)),
            ]),
            pushes,
        ))
    }

    /// Returns `timeMachineArena.getDefendRank` (`TmArenaProxy.lua:136-150` & `TmArenaRankPanel.lua:338-339`).
    pub fn tm_get_defend_rank(
        &mut self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        struct TmDefendRankRow {
            uid: u64,
            defend_num: u32,
            uname: String,
            utid: u32,
            fight_force: u64,
            dress_id: u32,
            pos: u32,
            pid: String,
        }
        let _ = self.ensure_registered(player);
        let server_num = parse_server_id_num(&player.server_id);
        let mut entries: Vec<TmDefendRankRow> = Vec::new();
        for (&pos, comp) in &self.ladder {
            let defend_num = if comp.is_npc {
                0
            } else {
                self.tm_defend_num.get(&comp.uid).copied().unwrap_or(0)
            };
            let p_info = all_players.get(&comp.uid);
            entries.push(TmDefendRankRow {
                uid: comp.uid,
                defend_num,
                uname: p_info.map_or_else(|| comp.uname.clone(), |p| p.uname.clone()),
                utid: p_info.map_or_else(
                    || comp.protagonist_utid(),
                    |p| normalize_protagonist_utid(p.utid, p.uid),
                ),
                fight_force: p_info.map_or(comp.fight_force, PlayerState::fight_force),
                dress_id: p_info.map_or(0, |p| p.dress_id),
                pos,
                pid: p_info.map_or_else(|| format!("pid_{}", comp.uid), |p| p.pid.clone()),
            });
        }
        entries.sort_by(|a, b| b.defend_num.cmp(&a.defend_num).then_with(|| a.pos.cmp(&b.pos)));

        let mut self_rank = 0u32;
        let mut rank_list = Vec::with_capacity(entries.len().min(50));
        for (idx, row_entry) in entries.into_iter().take(50).enumerate() {
            let r = (idx + 1) as u32;
            if row_entry.uid == player.uid {
                self_rank = r;
            }
            let mut row = vec![
                ("rank", DtoValue::from(r)),
                ("server_id", DtoValue::from(server_num)),
                ("uid", DtoValue::from(row_entry.uid)),
                ("pid", DtoValue::from(row_entry.pid)),
                ("uname", DtoValue::from(row_entry.uname)),
                ("guild_name", DtoValue::from("")),
                ("defend_num", DtoValue::from(row_entry.defend_num)),
                ("fight_force", DtoValue::from(row_entry.fight_force)),
                ("utid", DtoValue::from(row_entry.utid)),
                ("quality", DtoValue::from(5u32)),
                ("avatar_id", DtoValue::from(row_entry.utid)),
                ("title_id", DtoValue::from(0u32)),
            ];
            if row_entry.dress_id > 0 {
                row.push(("dress_id", DtoValue::from(row_entry.dress_id)));
            }
            rank_list.push(DtoValue::map(row));
        }

        let my_defend = self.tm_defend_num.get(&player.uid).copied().unwrap_or(0);
        let mut self_row = vec![
            ("teamType", DtoValue::from(1u32)),
            ("uname", DtoValue::from(player.uname.as_str())),
            ("guild_name", DtoValue::from("")),
            ("defend_num", DtoValue::from(my_defend)),
            ("fight_force", DtoValue::from(player.fight_force())),
            ("rank", DtoValue::from(self_rank)),
            ("utid", DtoValue::from(normalize_protagonist_utid(player.utid, player.uid))),
            ("quality", DtoValue::from(5u32)),
            ("avatar_id", DtoValue::from(normalize_protagonist_utid(player.utid, player.uid))),
            ("title_id", DtoValue::from(0u32)),
        ];
        if player.dress_id > 0 {
            self_row.push(("dress_id", DtoValue::from(player.dress_id)));
        }

        DtoValue::map([
            ("err", DtoValue::from("ok")),
            ("self", DtoValue::map(self_row)),
            ("rank", DtoValue::Array(rank_list)),
        ])
    }

    /// Returns `timeMachineArena.getRankHistory` (`TmArenaProxy.lua:173-187`).
    pub fn tm_get_rank_history(&self, uid: u64, now_ts: u64) -> DtoValue {
        DtoValue::map([
            ("err", DtoValue::from("ok")),
            ("rankInfo", DtoValue::Array(self.tm_rank_history_entries(uid, now_ts))),
        ])
    }

    /// Claims `timeMachineArena.recRankReward` (`TmArenaProxy.lua:106-134`, `timeMachine_challenge_reward` rank 1).
    pub fn tm_rec_rank_reward(
        &mut self,
        player: &mut PlayerState,
        activity_day: u64,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let day = if activity_day == 0 {
            (now_ts / 86_400).saturating_sub(1) * 86_400
        } else {
            activity_day
        };
        if self
            .tm_claimed_rank_days
            .get(&player.uid)
            .is_some_and(|s| s.contains(&day))
        {
            return Ok((DtoValue::from("received"), Vec::new()));
        }
        let rewards = [
            RewardEntry::Item {
                tid: 10_015,
                qty: 10_000,
            },
            RewardEntry::Item {
                tid: 28_929,
                qty: 1,
            },
            RewardEntry::Item {
                tid: 20_413,
                qty: 2,
            },
            RewardEntry::TmTreasureCoin(800),
        ];
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.tm_claimed_rank_days
            .entry(player.uid)
            .or_default()
            .insert(day);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn tm_rec_today_reward(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if self.tm_rec_day.get(&player.uid).copied() == Some(1) {
            return Ok((DtoValue::from("received"), Vec::new()));
        }
        let pushes = grant_rewards_to_player(player, &[RewardEntry::Gold(50)], now_ts)?;
        self.tm_rec_day.insert(player.uid, 1);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn tm_rec_challenge_reward(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if self.tm_rec_challenge.get(&player.uid).copied() == Some(1) {
            return Ok((DtoValue::from("received"), Vec::new()));
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::TmTreasureCoin(300), RewardEntry::ArenaCoin(100)],
            now_ts,
        )?;
        self.tm_rec_challenge.insert(player.uid, 1);
        Ok((DtoValue::from("ok"), pushes))
    }

    /// Builds `HeroFormationInfo:init(ret)` payload for `timeMachineArena.getFormation`,
    /// `timeMachineDotaTop.getFormation`, and synthetic rank/other-player formation views.
    /// Emits 1-based slot keys `"1".."6"`, omits unoccupied (`hid == 0`) slots, and includes
    /// full non-TM `HeroFormationInfo` fields (`soulStone`, `soulJade`, `topanimal`, `bingfu`,
    /// `bingshu`, `jobSkill`, `arrCounsellor`, `morePowerOpenCount`, `spirit`, `yanWu`, `brochure`).
    pub fn build_other_formation_dto(
        &self,
        target_pid_or_uid: &str,
        fallback_player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        fn empty_subslots(count: u8) -> DtoValue {
            let mut m = BTreeMap::new();
            for sub in 1..=count {
                m.insert(sub.to_string(), DtoValue::Map(BTreeMap::new()));
            }
            DtoValue::Map(m)
        }

        fn enrich_hero_dto(hero: &HeroInstance) -> DtoValue {
            let mut hdto = hero.to_hero_dto();
            if let DtoValue::Map(ref mut hm) = hdto {
                let mut arr_skill = BTreeMap::new();
                if hero.normal_skill_id > 0 {
                    arr_skill.insert(hero.normal_skill_id.to_string(), DtoValue::from(1u32));
                }
                if hero.rage_skill_id > 0 {
                    arr_skill.insert(hero.rage_skill_id.to_string(), DtoValue::from(1u32));
                }
                let mut hero_attr = BTreeMap::new();
                hero_attr.insert("hpBase".to_owned(), DtoValue::from(hero.max_hp.max(1_000)));
                hero_attr.insert("meleeDefBase".to_owned(), DtoValue::from(hero.pdef.max(100)));
                hero_attr.insert("magicDefBase".to_owned(), DtoValue::from(hero.mdef.max(100)));
                hero_attr.insert("generalAtkBase".to_owned(), DtoValue::from(hero.atk.max(200)));

                hm.insert("equip".to_owned(), DtoValue::Map(BTreeMap::new()));
                hm.insert("spirit".to_owned(), empty_subslots(6));
                hm.insert("yanWu".to_owned(), empty_subslots(4));
                hm.insert("brochure".to_owned(), empty_subslots(6));
                hm.insert("arrSkill".to_owned(), DtoValue::Map(arr_skill));
                hm.insert("heroAttr".to_owned(), DtoValue::Map(hero_attr));
            }
            hdto
        }

        fn assemble_root(
            user_info: BTreeMap<String, DtoValue>,
            pos_map: BTreeMap<String, DtoValue>,
            all_heros: BTreeMap<String, DtoValue>,
        ) -> DtoValue {
            DtoValue::map([
                ("userInfo", DtoValue::Map(user_info)),
                ("position", DtoValue::Map(pos_map)),
                ("partner", DtoValue::Map(BTreeMap::new())),
                ("buddy", DtoValue::Map(BTreeMap::new())),
                ("godanimal", DtoValue::Map(BTreeMap::new())),
                ("topanimal", DtoValue::Map(BTreeMap::new())),
                ("soulStone", empty_subslots(6)),
                ("soulJade", empty_subslots(6)),
                ("bingfu", DtoValue::Map(BTreeMap::new())),
                ("bingshu", DtoValue::Map(BTreeMap::new())),
                ("jobSkill", DtoValue::Map(BTreeMap::new())),
                ("arrCounsellor", DtoValue::Map(BTreeMap::new())),
                ("morePowerOpenCount", DtoValue::from(0u32)),
                ("morale", DtoValue::from(0u32)),
                ("allHeros", DtoValue::Map(all_heros)),
            ])
        }

        let stripped = target_pid_or_uid
            .strip_prefix("pid_")
            .unwrap_or(target_pid_or_uid);
        let parsed_uid = stripped.parse::<u64>().ok();
        let real_target = parsed_uid
            .and_then(|id| all_players.get(&id))
            .or_else(|| all_players.values().find(|p| p.pid == target_pid_or_uid));

        if let Some(other) = real_target {
            let mut user_info = BTreeMap::new();
            let fc = other.fight_force();
            user_info.insert(
                other.uid.to_string(),
                DtoValue::map([
                    ("uid", DtoValue::from(other.uid)),
                    ("pid", DtoValue::from(other.pid.as_str())),
                    ("uname", DtoValue::from(other.uname.as_str())),
                    ("level", DtoValue::from(other.level)),
                    ("utid", DtoValue::from(normalize_protagonist_utid(other.utid, other.uid))),
                    ("fc", DtoValue::from(fc)),
                    ("fight_force", DtoValue::from(fc)),
                    ("vip", DtoValue::from(other.vip)),
                    ("dress_id", DtoValue::from(other.dress_id)),
                    ("quality", DtoValue::from(5u32)),
                    ("avatar_id", DtoValue::from(other.utid.max(1))),
                    ("guild_id", DtoValue::from(0u64)),
                    ("guild_name", DtoValue::from("")),
                ]),
            );
            let mut pos_map = BTreeMap::new();
            let mut all_heros = BTreeMap::new();
            for (slot_idx, &hid) in other.roster.formation.iter().enumerate() {
                if hid != 0 {
                    if let Some(hero) = other.roster.heroes.get(&hid) {
                        let slot = slot_idx + 1;
                        pos_map.insert(slot.to_string(), DtoValue::from(hid));
                        all_heros.insert(hid.to_string(), enrich_hero_dto(hero));
                    }
                }
            }
            if all_heros.is_empty() {
                let syn_hid = 90_000_001u64;
                let hdto = enrich_hero_dto(&HeroInstance::from_template(
                    syn_hid,
                    other.utid.max(1),
                    other.level.max(1),
                ));
                pos_map.insert("1".to_owned(), DtoValue::from(syn_hid));
                all_heros.insert(syn_hid.to_string(), hdto);
            }
            return assemble_root(user_info, pos_map, all_heros);
        }

        let (t_uid, t_name, t_level, t_fc, t_utid, t_htid) = parsed_uid
            .and_then(|id| self.uid_to_pos.get(&id).and_then(|pos| self.ladder.get(pos)))
            .or_else(|| self.ladder.get(&1))
            .map_or_else(
                || {
                    (
                        1u64,
                        "Lôi Chủ Thời Không".to_owned(),
                        fallback_player.level.max(1),
                        8_000u64,
                        1u32,
                        401u32,
                    )
                },
                |c| {
                    (
                        c.uid,
                        c.uname.clone(),
                        c.level.max(1),
                        c.fight_force,
                        c.protagonist_utid(),
                        c.lead_htid.max(1),
                    )
                },
            );

        let mut user_info = BTreeMap::new();
        user_info.insert(
            t_uid.to_string(),
            DtoValue::map([
                ("uid", DtoValue::from(t_uid)),
                ("pid", DtoValue::from(format!("pid_{t_uid}"))),
                ("uname", DtoValue::from(t_name)),
                ("level", DtoValue::from(t_level)),
                ("utid", DtoValue::from(t_utid)),
                ("fc", DtoValue::from(t_fc)),
                ("fight_force", DtoValue::from(t_fc)),
                ("vip", DtoValue::from(0u32)),
                ("dress_id", DtoValue::from(1u32)),
                ("quality", DtoValue::from(5u32)),
                ("avatar_id", DtoValue::from(t_htid)),
                ("guild_id", DtoValue::from(0u64)),
                ("guild_name", DtoValue::from("")),
            ]),
        );
        let syn_hid = 90_000_001u64;
        let hdto = enrich_hero_dto(&HeroInstance::from_template(syn_hid, t_htid, t_level));
        let mut pos_map = BTreeMap::new();
        pos_map.insert("1".to_owned(), DtoValue::from(syn_hid));
        let mut all_heros = BTreeMap::new();
        all_heros.insert(syn_hid.to_string(), hdto);

        assemble_root(user_info, pos_map, all_heros)
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let pos = self.uid_to_pos.get(&uid).copied().unwrap_or(0);
        let used = self.attacks_used.get(&uid).copied().unwrap_or(0);
        let bought = self.attacks_bought.get(&uid).copied().unwrap_or(0);
        let wins = self.wins_today.get(&uid).copied().unwrap_or(0);
        let hist_min = self.history_min_pos.get(&uid).copied().unwrap_or(pos);
        let reward_time = self.last_reward_time.get(&uid).copied().unwrap_or(0);
        let tm_atk = self.tm_atk_num.get(&uid).copied().unwrap_or(0);
        let tm_day = self.tm_rec_day.get(&uid).copied().unwrap_or(0);
        let tm_chal = self.tm_rec_challenge.get(&uid).copied().unwrap_or(0);
        let tm_defend = self.tm_defend_num.get(&uid).copied().unwrap_or(0);
        let tm_rank_days: Vec<DtoValue> = self
            .tm_claimed_rank_days
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let claimed: Vec<DtoValue> = self
            .claimed_num_rewards
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();

        if pos == 0
            && used == 0
            && bought == 0
            && wins == 0
            && claimed.is_empty()
            && tm_atk == 0
            && tm_day == 0
            && tm_chal == 0
            && tm_defend == 0
            && tm_rank_days.is_empty()
        {
            return None;
        }

        let comp_dto = self.ladder.get(&pos).filter(|c| c.uid == uid).map(|c| {
            DtoValue::map([
                ("uname", DtoValue::from(c.uname.as_str())),
                ("level", DtoValue::from(c.level)),
                ("fight_force", DtoValue::from(c.fight_force)),
                ("utid", DtoValue::from(c.protagonist_utid())),
                ("lead_htid", DtoValue::from(c.lead_htid)),
            ])
        });

        Some(DtoValue::map([
            ("pos", DtoValue::from(pos)),
            ("hist_min", DtoValue::from(hist_min)),
            ("used", DtoValue::from(used)),
            ("bought", DtoValue::from(bought)),
            ("wins", DtoValue::from(wins)),
            ("reward_time", DtoValue::from(reward_time)),
            ("claimed_num", DtoValue::Array(claimed)),
            ("tm_atk", DtoValue::from(tm_atk)),
            ("tm_day", DtoValue::from(tm_day)),
            ("tm_chal", DtoValue::from(tm_chal)),
            ("tm_defend", DtoValue::from(tm_defend)),
            ("tm_rank_days", DtoValue::Array(tm_rank_days)),
            ("comp", comp_dto.unwrap_or(DtoValue::Null)),
        ]))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        let pos = m.get("pos").and_then(DtoValue::as_u32).unwrap_or(0);
        if pos > 0 {
            if let Some(old_pos) = self.uid_to_pos.insert(uid, pos) {
                if old_pos != pos
                    && self
                        .ladder
                        .get(&old_pos)
                        .is_some_and(|c| c.uid == uid)
                {
                    self.ladder.remove(&old_pos);
                }
            }
            if let Some(comp_m) = m.get("comp").and_then(DtoValue::as_map) {
                let comp = ArenaCompetitor {
                    uid,
                    uname: comp_m
                        .get("uname")
                        .and_then(DtoValue::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    level: comp_m.get("level").and_then(DtoValue::as_u32).unwrap_or(1),
                    fight_force: comp_m
                        .get("fight_force")
                        .and_then(DtoValue::as_u64)
                        .unwrap_or(1000),
                    position: pos,
                    is_npc: false,
                    utid: comp_m
                        .get("utid")
                        .and_then(DtoValue::as_u32)
                        .map_or_else(|| normalize_protagonist_utid(0, uid), |u| normalize_protagonist_utid(u, uid)),
                    lead_htid: comp_m
                        .get("lead_htid")
                        .and_then(DtoValue::as_u32)
                        .unwrap_or(1),
                };
                if let Some(existing) = self.ladder.insert(pos, comp) {
                    if existing.uid != uid && existing.is_npc {
                        let next_pos = self
                            .ladder
                            .keys()
                            .next_back()
                            .copied()
                            .unwrap_or(15)
                            + 1;
                        let mut moved = existing;
                        moved.position = next_pos;
                        self.uid_to_pos.insert(moved.uid, next_pos);
                        self.ladder.insert(next_pos, moved);
                    }
                }
            }
        }
        if let Some(v) = m.get("hist_min").and_then(DtoValue::as_u32) {
            self.history_min_pos.insert(uid, v);
        }
        if let Some(v) = m.get("used").and_then(DtoValue::as_u32) {
            self.attacks_used.insert(uid, v);
        }
        if let Some(v) = m.get("bought").and_then(DtoValue::as_u32) {
            self.attacks_bought.insert(uid, v);
        }
        if let Some(v) = m.get("wins").and_then(DtoValue::as_u32) {
            self.wins_today.insert(uid, v);
        }
        if let Some(v) = m.get("reward_time").and_then(DtoValue::as_u64) {
            if v > 0 {
                self.last_reward_time.insert(uid, v);
            }
        }
        if let Some(arr) = m.get("claimed_num").and_then(DtoValue::as_array) {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.claimed_num_rewards.insert(uid, set);
            }
        }
        if let Some(v) = m.get("tm_atk").and_then(DtoValue::as_u32) {
            self.tm_atk_num.insert(uid, v);
        }
        if let Some(v) = m.get("tm_day").and_then(DtoValue::as_u32) {
            self.tm_rec_day.insert(uid, v);
        }
        if let Some(v) = m.get("tm_chal").and_then(DtoValue::as_u32) {
            self.tm_rec_challenge.insert(uid, v);
        }
        if let Some(v) = m.get("tm_defend").and_then(DtoValue::as_u32) {
            self.tm_defend_num.insert(uid, v);
        }
        if let Some(arr) = m.get("tm_rank_days").and_then(DtoValue::as_array) {
            let set: BTreeSet<u64> = arr.iter().filter_map(DtoValue::as_u64).collect();
            if !set.is_empty() {
                self.tm_claimed_rank_days.insert(uid, set);
            }
        }
    }
}

// ============================================================================
// Section 3.5: Time Machine Progress (`tmProgress.*`), TreasureBox (`timeMachineTreasureBox.*`),
// HeroBook (`tmHeroBook.*` / `heroBook.*`), & SuperMap Tasks (`tmCrossGuildWar.*` / `crossGuildWar.*`)
// ============================================================================

/// `timeMachine_progress_reward.db` milestone tracker (`TreasureData.lua` & `TreasureProxy.lua`).
#[derive(Debug, Clone, Default)]
pub struct TmProgressEngine {
    claimed: BTreeMap<u64, BTreeSet<u32>>,
}

impl TmProgressEngine {
    const FC_GOALS: [(u32, u64, u64, u32); 25] = [
        (101, 2_000_000, 100, 20_006),
        (102, 5_000_000, 100, 20_006),
        (103, 10_000_000, 100, 20_006),
        (104, 20_000_000, 100, 20_006),
        (105, 50_000_000, 100, 20_006),
        (106, 100_000_000, 200, 20_007),
        (107, 200_000_000, 200, 20_007),
        (108, 400_000_000, 200, 20_007),
        (109, 600_000_000, 200, 20_007),
        (110, 800_000_000, 200, 20_007),
        (111, 1_000_000_000, 300, 20_007),
        (112, 1_300_000_000, 300, 20_007),
        (113, 1_600_000_000, 300, 20_007),
        (114, 2_000_000_000, 300, 20_007),
        (115, 2_500_000_000, 500, 20_008),
        (116, 3_000_000_000, 500, 20_008),
        (117, 3_500_000_000, 500, 20_008),
        (118, 4_000_000_000, 800, 20_008),
        (119, 4_500_000_000, 800, 20_008),
        (120, 5_000_000_000, 800, 20_009),
        (121, 6_000_000_000, 1_000, 20_009),
        (122, 7_000_000_000, 1_000, 20_009),
        (123, 8_000_000_000, 1_000, 20_009),
        (124, 9_000_000_000, 1_500, 20_009),
        (125, 10_000_000_000, 1_500, 20_009),
    ];

    const COPY_GOALS: [(u32, u64, u64); 25] = [
        (201, 100_510, 100),
        (202, 101_010, 100),
        (203, 101_510, 100),
        (204, 102_010, 100),
        (205, 102_510, 100),
        (206, 103_010, 200),
        (207, 103_510, 200),
        (208, 104_010, 200),
        (209, 104_510, 200),
        (210, 105_010, 200),
        (211, 105_510, 300),
        (212, 106_010, 300),
        (213, 106_510, 300),
        (214, 107_010, 300),
        (215, 107_510, 500),
        (216, 108_010, 500),
        (217, 108_510, 500),
        (218, 109_010, 800),
        (219, 109_510, 800),
        (220, 110_010, 800),
        (221, 111_010, 1_000),
        (222, 112_010, 1_000),
        (223, 113_010, 1_000),
        (224, 114_010, 1_500),
        (225, 115_010, 1_500),
    ];

    const MHT_GOALS: [(u32, u64, u64, u32); 25] = [
        (301, 10_020, 100, 20_006),
        (302, 10_040, 100, 20_006),
        (303, 10_060, 100, 20_006),
        (304, 10_080, 100, 20_006),
        (305, 10_100, 100, 20_006),
        (306, 10_110, 200, 20_007),
        (307, 10_120, 200, 20_007),
        (308, 10_130, 200, 20_007),
        (309, 10_140, 200, 20_007),
        (310, 10_150, 200, 20_007),
        (311, 10_160, 300, 20_007),
        (312, 10_170, 300, 20_007),
        (313, 10_180, 300, 20_007),
        (314, 10_190, 300, 20_007),
        (315, 10_200, 500, 20_008),
        (316, 10_210, 500, 20_008),
        (317, 10_220, 500, 20_008),
        (318, 10_230, 800, 20_008),
        (319, 10_240, 800, 20_008),
        (320, 10_250, 800, 20_009),
        (321, 10_260, 1_000, 20_009),
        (322, 10_270, 1_000, 20_009),
        (323, 10_280, 1_000, 20_009),
        (324, 10_290, 1_500, 20_009),
        (325, 10_300, 1_500, 20_009),
    ];

    pub fn new() -> Self {
        Self::default()
    }

    fn mht_progress_id(max_dota_layer: u32) -> u64 {
        if max_dota_layer > 0 {
            10_000 + u64::from(max_dota_layer)
        } else {
            0
        }
    }

    fn lookup_reward(id: u32) -> Option<(u8, u64, Vec<RewardEntry>)> {
        if let Some(&(_, goal, coin, gem_tid)) = Self::FC_GOALS.iter().find(|r| r.0 == id) {
            return Some((
                1,
                goal,
                vec![
                    RewardEntry::TmTreasureCoin(coin),
                    RewardEntry::Item {
                        tid: 20_005,
                        qty: 200,
                    },
                    RewardEntry::Item {
                        tid: gem_tid,
                        qty: 2,
                    },
                ],
            ));
        }
        if let Some(&(_, goal, coin)) = Self::COPY_GOALS.iter().find(|r| r.0 == id) {
            return Some((
                2,
                goal,
                vec![
                    RewardEntry::TmTreasureCoin(coin),
                    RewardEntry::Item {
                        tid: 19_180,
                        qty: 200,
                    },
                    RewardEntry::Item {
                        tid: 20_005,
                        qty: 200,
                    },
                ],
            ));
        }
        if let Some(&(_, goal, coin, gem_tid)) = Self::MHT_GOALS.iter().find(|r| r.0 == id) {
            return Some((
                3,
                goal,
                vec![
                    RewardEntry::TmTreasureCoin(coin),
                    RewardEntry::Item {
                        tid: 19_181,
                        qty: 200,
                    },
                    RewardEntry::Item {
                        tid: gem_tid,
                        qty: 2,
                    },
                ],
            ));
        }
        None
    }

    /// Returns `tmProgress.getInfo` (`TreasureData.lua` & `TreasurePanel.lua:161-183`).
    pub fn get_info(
        &self,
        player: &PlayerState,
        max_copy_stage_id: u32,
        max_dota_layer: u32,
    ) -> DtoValue {
        let mut data_map = BTreeMap::new();
        data_map.insert("1".to_owned(), DtoValue::from(player.fight_force()));
        data_map.insert("2".to_owned(), DtoValue::from(max_copy_stage_id));
        data_map.insert("3".to_owned(), DtoValue::from(Self::mht_progress_id(max_dota_layer)));

        let mut status_map = BTreeMap::new();
        if let Some(set) = self.claimed.get(&player.uid) {
            for &id in set {
                status_map.insert(id.to_string(), DtoValue::Bool(true));
            }
        }
        DtoValue::map([
            ("data", DtoValue::Map(data_map)),
            ("status", DtoValue::Map(status_map)),
        ])
    }

    /// Claims a Time Machine Progress milestone (`tmProgress.receiveReward`, `TreasureProxy.lua:21-46`).
    pub fn receive_reward(
        &mut self,
        player: &mut PlayerState,
        max_copy_stage_id: u32,
        max_dota_layer: u32,
        id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let Some((task_type, goal, rewards)) = Self::lookup_reward(id) else {
            return Err("invalid_progress_id");
        };
        let cur = match task_type {
            1 => player.fight_force(),
            2 => u64::from(max_copy_stage_id),
            _ => Self::mht_progress_id(max_dota_layer),
        };
        if cur < goal {
            return Err("goal_not_reached");
        }
        if self.claimed.get(&player.uid).is_some_and(|s| s.contains(&id)) {
            return Ok((DtoValue::from("received"), Vec::new()));
        }
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.claimed.entry(player.uid).or_default().insert(id);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let set = self.claimed.get(&uid)?;
        if set.is_empty() {
            return None;
        }
        Some(DtoValue::Array(set.iter().copied().map(DtoValue::from).collect()))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        if let Some(arr) = data.as_array() {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.claimed.insert(uid, set);
            }
        }
    }
}

/// `timeMachine_treasureBox.db` & `timeMachine_treasureBox_level.db` (`TreasureBoxData.lua` & `TreasureBoxProxy.lua`).
#[derive(Debug, Clone, Default)]
pub struct TmTreasureBoxEngine {
    boxes: BTreeMap<u64, [(u32, u64); 4]>,
}

impl TmTreasureBoxEngine {
    const BOX_SPECS: [(u32, u64); 4] = [
        (19_178, 5),
        (19_179, 6),
        (19_180, 15),
        (19_181, 20),
    ];
    const LEVEL_EXP: [u64; 10] = [
        0, 4_000, 10_000, 18_000, 30_000, 50_000, 75_000, 100_000, 150_000, 250_000,
    ];
    const OPEN_CAPS_SMALL: [u32; 10] = [50, 100, 150, 200, 300, 350, 350, 400, 450, 500];
    const OPEN_CAPS_LARGE: [u32; 10] = [20, 40, 60, 100, 125, 150, 175, 200, 225, 250];

    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_player_mut(&mut self, uid: u64) -> &mut [(u32, u64); 4] {
        self.boxes
            .entry(uid)
            .or_insert([(1, 0), (1, 0), (1, 0), (1, 0)])
    }

    pub fn get_info(&mut self, uid: u64) -> DtoValue {
        let arr = self.ensure_player_mut(uid);
        let list: Vec<DtoValue> = arr
            .iter()
            .enumerate()
            .map(|(i, &(level, exp))| {
                DtoValue::map([
                    ("id", DtoValue::from((i + 1) as u32)),
                    ("level", DtoValue::from(level)),
                    ("exp", DtoValue::from(exp)),
                ])
            })
            .collect();
        DtoValue::Array(list)
    }

    /// Opens `count` (or client-computed `openBoxNum`) boxes of `box_id` (`1..=4`),
    /// returning a drop dict compatible with `g.util:parseDropsToTable(ret)`.
    pub fn open_box(
        &mut self,
        player: &mut PlayerState,
        box_id: u32,
        explicit_count: Option<u32>,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(1..=4).contains(&box_id) {
            return Err("invalid_box_id");
        }
        let idx = (box_id - 1) as usize;
        let (cost_tid, box_exp) = Self::BOX_SPECS[idx];
        let owned = player.bag.count_by_tid(cost_tid);
        if owned == 0 {
            return Err("not_enough_items");
        }
        let (cur_lv, cur_exp) = self.ensure_player_mut(player.uid)[idx];
        let lv_idx = usize::try_from(cur_lv.saturating_sub(1)).unwrap_or(0).min(9);
        let count = match explicit_count {
            Some(c) if c > 0 => c.min(owned),
            _ => {
                let cap = if box_id <= 2 {
                    Self::OPEN_CAPS_SMALL[lv_idx]
                } else {
                    Self::OPEN_CAPS_LARGE[lv_idx]
                };
                let mut open_num = owned.min(cap).max(1);
                if (cur_lv as usize) < Self::LEVEL_EXP.len() {
                    let next_req = Self::LEVEL_EXP[cur_lv as usize];
                    if cur_exp < next_req {
                        let rem = next_req - cur_exp;
                        if cur_exp + u64::from(open_num) * box_exp > next_req {
                            open_num = u32::try_from(rem.div_ceil(box_exp)).unwrap_or(open_num);
                        }
                    }
                }
                open_num.min(owned).max(1)
            }
        };

        let mut staged_player = player.clone();
        let mut pushes = Vec::new();
        let deltas = staged_player.bag.consume_item(cost_tid, count)?;
        if let Some(bp) = BagState::build_update_push(&deltas, now_ts) {
            pushes.push(bp);
        }

        let copper_gain = i64::from(count) * i64::from(box_id) * 2_000;
        let coin_gain = count * box_id * 50;
        let reward_tid = 10_015u32;
        pushes.extend(grant_rewards_to_player(
            &mut staged_player,
            &[
                RewardEntry::Copper(copper_gain),
                RewardEntry::Item {
                    tid: reward_tid,
                    qty: coin_gain,
                },
            ],
            now_ts,
        )?);

        *player = staged_player;
        let state = self.ensure_player_mut(player.uid);
        state[idx].1 += u64::from(count) * box_exp;

        let mut item_map = BTreeMap::new();
        item_map.insert(reward_tid.to_string(), DtoValue::from(coin_gain));
        Ok((
            DtoValue::map([
                ("copper", DtoValue::from(copper_gain)),
                ("item", DtoValue::Map(item_map)),
            ]),
            pushes,
        ))
    }

    pub fn box_level_up(&mut self, uid: u64, box_id: u32) -> Result<DtoValue, &'static str> {
        if !(1..=4).contains(&box_id) {
            return Err("invalid_box_id");
        }
        let idx = (box_id - 1) as usize;
        let (lv, exp) = self.ensure_player_mut(uid)[idx];
        let mut new_lv = lv;
        for (i, &req_exp) in Self::LEVEL_EXP.iter().enumerate() {
            if req_exp <= exp {
                new_lv = (i + 1) as u32;
            }
        }
        if new_lv <= lv {
            return Err("not_enough_box_exp");
        }
        self.ensure_player_mut(uid)[idx].0 = new_lv;
        Ok(DtoValue::from("ok"))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let arr = self.boxes.get(&uid)?;
        if arr == &[(1, 0), (1, 0), (1, 0), (1, 0)] {
            return None;
        }
        Some(DtoValue::Array(
            arr.iter()
                .map(|&(lv, exp)| DtoValue::array([DtoValue::from(lv), DtoValue::from(exp)]))
                .collect(),
        ))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(arr) = data.as_array() else {
            return;
        };
        if arr.len() != 4 {
            return;
        }
        let mut parsed = [(1u32, 0u64); 4];
        for (i, entry) in arr.iter().enumerate() {
            if let Some(pair) = entry.as_array() {
                let lv = pair.first().and_then(DtoValue::as_u32).unwrap_or(1).max(1);
                let exp = pair.get(1).and_then(DtoValue::as_u64).unwrap_or(0);
                parsed[i] = (lv, exp);
            }
        }
        self.boxes.insert(uid, parsed);
    }
}

/// Time Machine Hero Book (`tmHeroBook.*` / `heroBook.*`, `HeroUnlockData.lua`).
#[derive(Debug, Clone, Default)]
pub struct HeroBookEngine {
    activated: BTreeMap<u64, BTreeSet<u32>>,
}

impl HeroBookEngine {
    /// Exact 32 `htid`s with non-empty `achievement_id` in `timeMachine_hero.db`
    /// (verified against `timeMachine_achievement_hero.db`).
    pub const UNLOCKABLE_HERO_HTIDS: [u32; 32] = [
        101, 102, 103, 104, 106, 107, 109, 116, 201, 202, 203, 204, 205, 206, 207, 208, 301, 302,
        303, 304, 305, 306, 307, 312, 401, 402, 403, 404, 405, 406, 407, 409,
    ];

    pub fn is_unlockable_htid(htid: u32) -> bool {
        Self::UNLOCKABLE_HERO_HTIDS.contains(&htid)
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Returns map `{ [htid_str]: 1 (unlockable) | 2 (activated) }` (`HeroUnlockData:parseData`),
    /// excluding protagonist `1`/`2` and all non-book hero templates.
    pub fn get_info(&self, player: &PlayerState) -> DtoValue {
        let mut out = BTreeMap::new();
        let act_set = self.activated.get(&player.uid);
        for hero in player.roster.heroes.values() {
            if Self::is_unlockable_htid(hero.htid) {
                let status = if act_set.is_some_and(|s| s.contains(&hero.htid)) {
                    2u32
                } else {
                    1u32
                };
                out.insert(hero.htid.to_string(), DtoValue::from(status));
            }
        }
        if let Some(set) = act_set {
            for &htid in set {
                if Self::is_unlockable_htid(htid) {
                    out.entry(htid.to_string()).or_insert_with(|| DtoValue::from(2u32));
                }
            }
        }
        DtoValue::Map(out)
    }

    pub fn activate(&mut self, uid: u64, htid: u32) -> Result<DtoValue, &'static str> {
        if !Self::is_unlockable_htid(htid) {
            return Err("invalid_htid");
        }
        self.activated.entry(uid).or_default().insert(htid);
        Ok(DtoValue::from("ok"))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let set: Vec<DtoValue> = self
            .activated
            .get(&uid)?
            .iter()
            .copied()
            .filter(|&htid| Self::is_unlockable_htid(htid))
            .map(DtoValue::from)
            .collect();
        if set.is_empty() {
            return None;
        }
        Some(DtoValue::Array(set))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        if let Some(arr) = data.as_array() {
            let set: BTreeSet<u32> = arr
                .iter()
                .filter_map(DtoValue::as_u32)
                .filter(|&htid| Self::is_unlockable_htid(htid))
                .collect();
            if !set.is_empty() {
                self.activated.insert(uid, set);
            }
        }
    }
}

/// Time Machine Cross-Guild Super Map Tasks (`tmCrossGuildWar.getTaskInfo`, `SuperMapTaskData.lua:37-47`).
/// Every returned key MUST exist in `timeMachine_clanContend_task.db` (`101..=110`, `151..=165`).
#[derive(Debug, Clone, Default)]
pub struct SuperMapTaskEngine {
    tasks: BTreeMap<u64, BTreeMap<u32, (u32, u32)>>,
}

impl SuperMapTaskEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_valid_task_id(task_id: u32) -> bool {
        (101..=110).contains(&task_id) || (151..=165).contains(&task_id)
    }

    pub fn get_task_info(&self, uid: u64) -> DtoValue {
        let mut out = BTreeMap::new();
        if let Some(map) = self.tasks.get(&uid) {
            for (&tid, &(cur, claimed)) in map {
                if Self::is_valid_task_id(tid) {
                    out.insert(
                        tid.to_string(),
                        DtoValue::array([DtoValue::from(cur), DtoValue::from(claimed)]),
                    );
                }
            }
        }
        DtoValue::Map(out)
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let map = self.tasks.get(&uid)?;
        if map.is_empty() {
            return None;
        }
        let mut out = BTreeMap::new();
        for (&tid, &(cur, claimed)) in map {
            out.insert(
                tid.to_string(),
                DtoValue::array([DtoValue::from(cur), DtoValue::from(claimed)]),
            );
        }
        Some(DtoValue::Map(out))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        let mut parsed = BTreeMap::new();
        for (k, v) in m {
            if let (Ok(tid), Some(arr)) = (k.parse::<u32>(), v.as_array()) {
                if Self::is_valid_task_id(tid) {
                    let cur = arr.first().and_then(DtoValue::as_u32).unwrap_or(0);
                    let claimed = arr.get(1).and_then(DtoValue::as_u32).unwrap_or(0);
                    parsed.insert(tid, (cur, claimed));
                }
            }
        }
        if !parsed.is_empty() {
            self.tasks.insert(uid, parsed);
        }
    }
}

/// Persistent per-player SuperMap battle state (`[tm]CrossGuildWar.*`).
#[derive(Debug, Clone)]
pub struct SuperMapPlayerState {
    pub registered: bool,
    pub in_map: bool,
    pub state: u32,
    pub points: u32,
    pub energy: u32,
    pub dead_num: u32,
    pub last_dead_time: u64,
    pub free_revive_num: u32,
    pub current_build_id: u32,
    pub target_build_id: u32,
    pub march_start_time: u64,
    pub march_need_sec: u32,
    pub proceed_start_time: u64,
    pub pvp_kills: u32,
    pub pve_kills: u32,
    pub claimed_guild_gifts: BTreeSet<String>,
    pub battle_logs: Vec<(u64, u64, u32, u32, String, u64)>,
}

impl Default for SuperMapPlayerState {
    fn default() -> Self {
        Self {
            registered: false,
            in_map: false,
            state: 1, // GWUS_WATCH
            points: 0,
            energy: 100,
            dead_num: 0,
            last_dead_time: 0,
            free_revive_num: 0,
            current_build_id: 100_601,
            target_build_id: 0,
            march_start_time: 0,
            march_need_sec: 0,
            proceed_start_time: 0,
            pvp_kills: 0,
            pve_kills: 0,
            claimed_guild_gifts: BTreeSet::new(),
            battle_logs: Vec::new(),
        }
    }
}

/// Time Machine & Base Cross-Guild SuperMap Engine (`[tm]CrossGuildWar.*`, `SuperMap*Proxy.lua`).
#[derive(Debug, Clone, Default)]
pub struct SuperMapEngine {
    players: BTreeMap<u64, SuperMapPlayerState>,
}

impl SuperMapEngine {
    pub fn new() -> Self {
        Self::default()
    }

    fn effective_guild_id(p: &PlayerState) -> u64 {
        if p.cross_guild_id > 0 {
            p.cross_guild_id
        } else if p.guild_id > 0 {
            p.guild_id
        } else {
            10_000 + (p.uid % 10_000)
        }
    }

    fn effective_guild_name(p: &PlayerState) -> String {
        if !p.cross_guild_name.is_empty() {
            p.cross_guild_name.clone()
        } else if !p.guild_name.is_empty() {
            p.guild_name.clone()
        } else {
            format!("Quân Đoàn {}", p.uname)
        }
    }

    fn effective_guild_level(p: &PlayerState) -> u32 {
        if p.cross_guild_id > 0 {
            p.cross_guild_level.max(1)
        } else {
            5
        }
    }

    fn effective_guild_icon(p: &PlayerState) -> u32 {
        if p.cross_guild_id > 0 {
            p.cross_guild_icon.max(1)
        } else {
            1
        }
    }

    fn build_march_dto(st: &SuperMapPlayerState) -> DtoValue {
        let march_end = if st.march_need_sec > 0 {
            st.march_start_time + u64::from(st.march_need_sec)
        } else {
            0
        };
        DtoValue::map([
            ("CurrentBuildId", DtoValue::from(st.current_build_id)),
            ("TargetBuildId", DtoValue::from(st.target_build_id)),
            ("MarchStartTime", DtoValue::from(st.march_start_time)),
            ("MarchEndTime", DtoValue::from(march_end)),
            ("MarchNeedSec", DtoValue::from(st.march_need_sec)),
        ])
    }

    fn build_war_info_dto(st: &SuperMapPlayerState) -> DtoValue {
        DtoValue::map([
            ("State", DtoValue::from(st.state)),
            ("Energy", DtoValue::from(st.energy)),
            ("MarchData", Self::build_march_dto(st)),
        ])
    }

    fn build_base_user_info_dto(p: &PlayerState) -> DtoValue {
        let sid = parse_server_id_num(&p.server_id);
        let gid = Self::effective_guild_id(p);
        DtoValue::map([
            ("Uid", DtoValue::from(p.uid)),
            ("Pid", DtoValue::from(p.pid.as_str())),
            ("RoleName", DtoValue::from(p.uname.as_str())),
            ("ServerId", DtoValue::from(sid)),
            ("Power", DtoValue::from(p.fight_force())),
            ("GuildId", DtoValue::from(gid)),
            ("UtID", DtoValue::from(p.utid.max(1))),
            ("DressID", DtoValue::from(p.dress_id)),
            ("TitleID", DtoValue::from(p.title_id)),
            ("AvatarID", DtoValue::from(p.avatar_id)),
            ("Quality", DtoValue::from(p.quality.max(2))),
            ("Level", DtoValue::from(p.level)),
            ("Vip", DtoValue::from(p.vip)),
        ])
    }

    fn build_all_data_dto(
        &self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let st = self.players.get(&player.uid).cloned().unwrap_or_default();
        let my_gid = Self::effective_guild_id(player);
        let my_gname = Self::effective_guild_name(player);
        let sid = parse_server_id_num(&player.server_id);

        let self_info = DtoValue::map([
            ("ReviveReduction", DtoValue::from(0u32)),
            ("Points", DtoValue::from(st.points)),
            ("DeadNum", DtoValue::from(st.dead_num)),
            ("LastDeadTime", DtoValue::from(st.last_dead_time)),
            ("FreeReviveNum", DtoValue::from(st.free_revive_num)),
            ("Power", DtoValue::from(player.fight_force())),
            ("UserWarInfo", Self::build_war_info_dto(&st)),
        ]);

        let mut user_list = Vec::new();
        let mut guild_map: BTreeMap<u64, (String, u32)> = BTreeMap::new();
        guild_map.insert(my_gid, (my_gname, sid));
        for (&other_uid, other) in all_players {
            if other_uid == player.uid {
                continue;
            }
            let ost = self.players.get(&other_uid).cloned().unwrap_or_default();
            let ogid = Self::effective_guild_id(other);
            guild_map
                .entry(ogid)
                .or_insert_with(|| (Self::effective_guild_name(other), parse_server_id_num(&other.server_id)));
            user_list.push(DtoValue::map([
                ("UserWarInfo", Self::build_war_info_dto(&ost)),
                ("UserInfo", Self::build_base_user_info_dto(other)),
            ]));
        }

        let rival_gid = 99_001u64;
        guild_map
            .entry(rival_gid)
            .or_insert_with(|| ("Bá Nghiệp Quân".to_owned(), sid));

        // Authentic `timeMachine_clanContend_city` (`100601`, `100301`, `100302`) and
        // `timeMachine_clanContend_build` (`1003`, `1002`, `1005`) IDs.
        let build_list = DtoValue::Array(vec![
            DtoValue::map([
                ("BuildId", DtoValue::from(100_601u32)),
                ("BuildHP", DtoValue::from(15u32)),
                ("GuildId", DtoValue::from(my_gid)),
                ("InitGuildId", DtoValue::from(my_gid)),
                ("BuildTId", DtoValue::from(1003u32)),
                ("TiledPos", DtoValue::from(23_017u64)),
                ("DoBattleQueue", DtoValue::Array(Vec::new())),
            ]),
            DtoValue::map([
                ("BuildId", DtoValue::from(100_301u32)),
                ("BuildHP", DtoValue::from(25u32)),
                ("GuildId", DtoValue::from(0u64)),
                ("InitGuildId", DtoValue::from(0u64)),
                ("BuildTId", DtoValue::from(1002u32)),
                ("TiledPos", DtoValue::from(24_017u64)),
                ("DoBattleQueue", DtoValue::Array(Vec::new())),
            ]),
            DtoValue::map([
                ("BuildId", DtoValue::from(100_302u32)),
                ("BuildHP", DtoValue::from(60u32)),
                ("GuildId", DtoValue::from(rival_gid)),
                ("InitGuildId", DtoValue::from(rival_gid)),
                ("BuildTId", DtoValue::from(1005u32)),
                ("TiledPos", DtoValue::from(25_017u64)),
                ("DoBattleQueue", DtoValue::Array(Vec::new())),
            ]),
        ]);

        let join_guilds: Vec<DtoValue> = guild_map
            .into_iter()
            .map(|(gid, (gname, gsid))| {
                DtoValue::map([
                    ("GuildId", DtoValue::from(gid)),
                    ("GuildName", DtoValue::from(gname)),
                    ("ServerId", DtoValue::from(gsid)),
                ])
            })
            .collect();

        DtoValue::map([
            ("BattleField", DtoValue::from(1u32)),
            ("SelfUserInfo", self_info),
            ("UserList", DtoValue::Array(user_list)),
            ("BuildList", build_list),
            ("JoinGuildInfo", DtoValue::Array(join_guilds)),
        ])
    }

    pub fn user_enter(
        &mut self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
        now_ts: u64,
    ) -> (DtoValue, Vec<PushPacket>) {
        {
            let st = self.players.entry(player.uid).or_default();
            st.in_map = true;
            if st.proceed_start_time == 0 {
                st.proceed_start_time = now_ts.saturating_sub(3_600);
            }
        }
        let all_data = self.build_all_data_dto(player, all_players);
        let pushes = vec![PushPacket::new("guildWar.PushUserMapAllData", all_data, now_ts)];
        let ret = DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ret", DtoValue::from("ok")),
            ("guild_gift", DtoValue::Map(BTreeMap::new())),
            ("speed_up_cost", DtoValue::from(20u32)),
        ]);
        (ret, pushes)
    }

    pub fn user_leave(&mut self, uid: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        st.in_map = false;
        DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ret", DtoValue::from("ok")),
        ])
    }

    pub fn just_play(&mut self, uid: u64, now_ts: u64) -> (DtoValue, Vec<PushPacket>) {
        let st = self.players.entry(uid).or_default();
        st.in_map = true;
        st.state = 3; // GWUS_DEF_ATK
        let state_push = PushPacket::new(
            "guildWar.PushUserStateChange",
            DtoValue::map([
                ("Uid", DtoValue::from(uid)),
                ("State", DtoValue::from(st.state)),
            ]),
            now_ts,
        );
        let ret = DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ReviveReduction", DtoValue::from(0u32)),
            ("speed_up_cost", DtoValue::from(20u32)),
        ]);
        (ret, vec![state_push])
    }

    pub fn pre_march(&self, _uid: u64, target_build_id: u32) -> DtoValue {
        let sec = if target_build_id > 0 { 5u32 } else { 0u32 };
        DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ret", DtoValue::from(sec)),
        ])
    }

    pub fn march(
        &mut self,
        uid: u64,
        target_build_id: u32,
        now_ts: u64,
    ) -> (DtoValue, Vec<PushPacket>) {
        let target = if target_build_id > 0 {
            target_build_id
        } else {
            100_301
        };
        let st = self.players.entry(uid).or_default();
        st.state = 2; // GWUS_MARCH
        st.target_build_id = target;
        st.march_start_time = now_ts;
        st.march_need_sec = 5;
        st.energy = st.energy.saturating_sub(1);
        let march_push = PushPacket::new(
            "guildWar.PushUserMarch",
            DtoValue::map([
                ("Uid", DtoValue::from(uid)),
                ("State", DtoValue::from(st.state)),
                ("MarchData", Self::build_march_dto(st)),
            ]),
            now_ts,
        );
        let ret = DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("Uid", DtoValue::from(uid)),
            ("TargetBuildId", DtoValue::from(target)),
        ]);
        (ret, vec![march_push])
    }

    pub fn march_speed_up(&mut self, uid: u64, now_ts: u64) -> (DtoValue, Vec<PushPacket>) {
        let st = self.players.entry(uid).or_default();
        if st.target_build_id > 0 {
            st.current_build_id = st.target_build_id;
        }
        st.target_build_id = 0;
        st.march_need_sec = 0;
        st.state = 3; // GWUS_DEF_ATK
        let pos_push = PushPacket::new(
            "guildWar.PushUserChangePos",
            DtoValue::map([
                ("Uid", DtoValue::from(uid)),
                ("State", DtoValue::from(st.state)),
                ("MarchData", Self::build_march_dto(st)),
            ]),
            now_ts,
        );
        let ret = DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ret", DtoValue::from("ok")),
        ]);
        (ret, vec![pos_push])
    }

    pub fn reborn(&mut self, uid: u64, now_ts: u64) -> (DtoValue, Vec<PushPacket>) {
        let st = self.players.entry(uid).or_default();
        st.state = 4; // GWUS_DEAD
        st.dead_num = st.dead_num.saturating_add(1);
        st.last_dead_time = now_ts;
        let state_push = PushPacket::new(
            "guildWar.PushUserStateChange",
            DtoValue::map([
                ("Uid", DtoValue::from(uid)),
                ("State", DtoValue::from(st.state)),
                ("DeadNum", DtoValue::from(st.dead_num)),
                ("LastDeadTime", DtoValue::from(st.last_dead_time)),
            ]),
            now_ts,
        );
        let ret = DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ret", DtoValue::from("ok")),
        ]);
        (ret, vec![state_push])
    }

    pub fn revive(&mut self, uid: u64, now_ts: u64) -> (DtoValue, Vec<PushPacket>) {
        let st = self.players.entry(uid).or_default();
        st.state = 3; // GWUS_DEF_ATK
        st.free_revive_num = st.free_revive_num.saturating_add(1);
        st.energy = st.energy.max(100);
        let revive_push = PushPacket::new(
            "guildWar.PushUserRevive",
            DtoValue::map([
                ("Uid", DtoValue::from(uid)),
                ("State", DtoValue::from(st.state)),
                ("FreeReviveNum", DtoValue::from(st.free_revive_num)),
            ]),
            now_ts,
        );
        let ret = DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ret", DtoValue::from("ok")),
        ]);
        (ret, vec![revive_push])
    }

    pub fn challenge(
        &mut self,
        player: &mut PlayerState,
        target_uid: u64,
        copy_engine: &mut CopyCampaignEngine,
        now_ts: u64,
    ) -> (DtoValue, Vec<PushPacket>) {
        let brid = copy_engine.alloc_brid();
        let t1 = extract_player_combat_units(player);
        let t2 = vec![CombatUnit::monster(90_000_001, 100_101, 0, player.level.max(1))];
        let u1 = build_user_battle_dto_with_utid(
            player.uid,
            &player.uname,
            player.utid,
            player.level,
            player.vip,
            player.fight_force(),
            player.dress_id,
        );
        let u2 = build_user_battle_dto(
            target_uid,
            if target_uid == 0 {
                "Thủ Vệ Thành Trì"
            } else {
                "Đối Thủ Bá Nghiệp"
            },
            player.level.max(1),
            0,
            player.fight_force() / 2,
            0,
        );
        let sim = simulate_battle(brid, false, &t1, &t2, u1, u2, &[]);
        let is_win = sim.is_win;
        copy_engine.record_battle(sim);

        let st = self.players.entry(player.uid).or_default();
        let gain_pts = if is_win {
            if target_uid == 0 { 1 } else { 10 }
        } else {
            1
        };
        st.points = st.points.saturating_add(gain_pts);
        st.energy = st.energy.saturating_sub(if target_uid == 0 { 1 } else { 5 });
        if is_win {
            if target_uid == 0 {
                st.pve_kills = st.pve_kills.saturating_add(1);
            } else {
                st.pvp_kills = st.pvp_kills.saturating_add(1);
            }
        }
        st.battle_logs.push((
            player.uid,
            target_uid,
            st.current_build_id,
            u32::from(is_win),
            brid.to_string(),
            now_ts,
        ));
        if st.battle_logs.len() > 50 {
            let excess = st.battle_logs.len() - 50;
            st.battle_logs.drain(0..excess);
        }

        let pts_push = PushPacket::new(
            "guildWar.PushUserPointsChange",
            DtoValue::map([
                ("Uid", DtoValue::from(player.uid)),
                ("Points", DtoValue::from(st.points)),
            ]),
            now_ts,
        );
        let ret = DtoValue::map([
            ("err", DtoValue::from(0u32)),
            ("ret", DtoValue::from("ok")),
            ("brid", DtoValue::from(brid)),
            ("isWin", DtoValue::from(is_win)),
            ("points", DtoValue::from(st.points)),
        ]);
        (ret, vec![pts_push])
    }

    pub fn register(&mut self, player: &PlayerState) -> DtoValue {
        let st = self.players.entry(player.uid).or_default();
        let ret_status = if st.registered { "have_reg" } else { "ok" };
        st.registered = true;
        let fc = player.fight_force().max(10_000_000);
        DtoValue::map([
            ("ret", DtoValue::from(ret_status)),
            (
                "limit",
                DtoValue::map([
                    ("mem_num", DtoValue::from(15u32)),
                    ("fight_force", DtoValue::from(fc)),
                    ("sign_num", DtoValue::from(5u32)),
                ]),
            ),
        ])
    }

    pub fn get_proceed_info(&mut self, uid: u64, now_ts: u64) -> DtoValue {
        let st = self.players.entry(uid).or_default();
        if st.proceed_start_time == 0 {
            st.proceed_start_time = now_ts.saturating_sub(3_600);
        }
        let mut build_info = BTreeMap::new();
        build_info.insert("1001".to_owned(), DtoValue::from(1u32));
        build_info.insert("1002".to_owned(), DtoValue::from(1u32));
        DtoValue::map([
            ("build_code", DtoValue::from(3u32)),
            ("start_time", DtoValue::from(st.proceed_start_time)),
            ("build_info", DtoValue::Map(build_info)),
        ])
    }

    pub fn receive_proceed(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let rewards = [RewardEntry::Copper(50_000)];
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.players.entry(player.uid).or_default().proceed_start_time = now_ts;
        let reward_arr = DtoValue::Array(rewards.iter().copied().map(RewardEntry::to_triplet_dto).collect());
        let mut build_info = BTreeMap::new();
        build_info.insert("1001".to_owned(), DtoValue::from(1u32));
        build_info.insert("1002".to_owned(), DtoValue::from(1u32));
        let ret = DtoValue::map([
            ("build_code", DtoValue::from(3u32)),
            ("start_time", DtoValue::from(now_ts)),
            ("build_info", DtoValue::Map(build_info)),
            ("reward", reward_arr),
        ]);
        Ok((ret, pushes))
    }

    pub fn receive_guild_gift(
        &mut self,
        player: &mut PlayerState,
        product_id: u32,
        gift_index: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let key = format!("{product_id}_{gift_index}");
        if self
            .players
            .get(&player.uid)
            .is_some_and(|st| st.claimed_guild_gifts.contains(&key))
        {
            return Ok((DtoValue::from("busy"), Vec::new()));
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Copper(25_000), RewardEntry::TmTreasureCoin(50)],
            now_ts,
        )?;
        self.players
            .entry(player.uid)
            .or_default()
            .claimed_guild_gifts
            .insert(key);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn get_guild_rank_list(
        &self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let mut by_guild: BTreeMap<u64, (String, u32, u64, u32, u32, u32)> = BTreeMap::new();
        for p in all_players.values() {
            let gid = Self::effective_guild_id(p);
            let sid = parse_server_id_num(&p.server_id);
            let pts = u64::from(self.players.get(&p.uid).map_or(0, |s| s.points));
            let entry = by_guild.entry(gid).or_insert_with(|| {
                (
                    Self::effective_guild_name(p),
                    sid,
                    0,
                    0,
                    Self::effective_guild_level(p),
                    Self::effective_guild_icon(p),
                )
            });
            entry.2 = entry.2.saturating_add(p.fight_force());
            entry.3 = entry.3.saturating_add(pts as u32);
        }
        let my_gid = Self::effective_guild_id(player);
        let mut rows: Vec<(u64, String, u32, u64, u32, u32, u32)> = by_guild
            .into_iter()
            .map(|(gid, (name, sid, fc, pts, lv, icon))| (gid, name, sid, fc, pts, lv, icon))
            .collect();
        rows.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| b.3.cmp(&a.3)));

        let mut rank_list = BTreeMap::new();
        let mut self_rank = 1u32;
        let mut self_point = 0u32;
        for (idx, (gid, name, sid, fc, pts, lv, icon)) in rows.into_iter().take(50).enumerate() {
            let r = (idx + 1) as u32;
            if gid == my_gid {
                self_rank = r;
                self_point = pts;
            }
            rank_list.insert(
                r.to_string(),
                DtoValue::map([
                    ("cross_guild_id", DtoValue::from(gid)),
                    ("guild_id", DtoValue::from(gid)),
                    ("guild_name", DtoValue::from(name)),
                    ("guild_level", DtoValue::from(lv)),
                    ("fight_force", DtoValue::from(fc)),
                    ("guild_fight_force", DtoValue::from(fc)),
                    ("guild_icon", DtoValue::from(icon)),
                    ("guild_sid", DtoValue::from(sid)),
                    ("server_id", DtoValue::from(sid)),
                    ("points", DtoValue::from(pts)),
                    ("grain_num", DtoValue::from(0u32)),
                ]),
            );
        }

        DtoValue::map([
            ("rank_list", DtoValue::Map(rank_list)),
            ("bf_index", DtoValue::from(1u32)),
            ("self_rank", DtoValue::from(self_rank)),
            ("self_point", DtoValue::from(self_point)),
        ])
    }

    pub fn get_personal_rank_list(
        &self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let mut entries: Vec<(&PlayerState, u32)> = all_players
            .values()
            .map(|p| (p, self.players.get(&p.uid).map_or(0, |s| s.points)))
            .collect();
        entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.fight_force().cmp(&a.0.fight_force())));

        let mut rank_list = BTreeMap::new();
        let mut self_rank = 1u32;
        let mut self_point = 0u32;
        for (idx, (p, pts)) in entries.into_iter().take(50).enumerate() {
            let r = (idx + 1) as u32;
            if p.uid == player.uid {
                self_rank = r;
                self_point = pts;
            }
            let sid = parse_server_id_num(&p.server_id);
            let gid = Self::effective_guild_id(p);
            rank_list.insert(
                r.to_string(),
                DtoValue::map([
                    ("uid", DtoValue::from(p.uid)),
                    ("cg_uid", DtoValue::from(p.uid)),
                    ("pid", DtoValue::from(p.pid.as_str())),
                    ("uname", DtoValue::from(p.uname.as_str())),
                    ("quality", DtoValue::from(p.quality.max(2))),
                    ("vip", DtoValue::from(p.vip)),
                    ("dress_id", DtoValue::from(p.dress_id.max(1))),
                    ("avatar_id", DtoValue::from(p.avatar_id)),
                    ("title_id", DtoValue::from(p.title_id)),
                    ("htid", DtoValue::from(p.utid.max(1))),
                    ("utid", DtoValue::from(p.utid.max(1))),
                    ("level", DtoValue::from(p.level)),
                    ("fight_force", DtoValue::from(p.fight_force())),
                    ("server_id", DtoValue::from(sid)),
                    ("points", DtoValue::from(pts)),
                    ("cross_guild_id", DtoValue::from(gid)),
                    ("guild_id", DtoValue::from(gid)),
                    ("guild_name", DtoValue::from(Self::effective_guild_name(p))),
                    ("guild_level", DtoValue::from(Self::effective_guild_level(p))),
                    ("guild_icon", DtoValue::from(Self::effective_guild_icon(p))),
                    ("guild_sid", DtoValue::from(sid)),
                ]),
            );
        }

        DtoValue::map([
            ("rank_list", DtoValue::Map(rank_list)),
            ("self_rank", DtoValue::from(self_rank)),
            ("self_point", DtoValue::from(self_point)),
        ])
    }

    pub fn get_promoted(
        &self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let mut guild_entries = Vec::new();
        let mut seen = BTreeSet::new();
        for p in all_players.values() {
            let gid = Self::effective_guild_id(p);
            if seen.insert(gid) {
                guild_entries.push(DtoValue::map([
                    ("cross_guild_id", DtoValue::from(gid)),
                    ("guild_name", DtoValue::from(Self::effective_guild_name(p))),
                    ("guild_sid", DtoValue::from(parse_server_id_num(&p.server_id))),
                    ("fight_force", DtoValue::from(p.fight_force())),
                    ("guild_icon", DtoValue::from(Self::effective_guild_icon(p))),
                    ("guild_level", DtoValue::from(Self::effective_guild_level(p))),
                ]));
            }
        }
        if guild_entries.is_empty() {
            let gid = Self::effective_guild_id(player);
            guild_entries.push(DtoValue::map([
                ("cross_guild_id", DtoValue::from(gid)),
                ("guild_name", DtoValue::from(Self::effective_guild_name(player))),
                ("guild_sid", DtoValue::from(parse_server_id_num(&player.server_id))),
                ("fight_force", DtoValue::from(player.fight_force())),
                ("guild_icon", DtoValue::from(Self::effective_guild_icon(player))),
                ("guild_level", DtoValue::from(Self::effective_guild_level(player))),
            ]));
        }

        let empty_group = DtoValue::map([
            ("1", DtoValue::Array(Vec::new())),
            ("2", DtoValue::Array(Vec::new())),
            ("3", DtoValue::Array(Vec::new())),
            ("4", DtoValue::Array(Vec::new())),
        ]);
        let page1 = DtoValue::map([
            ("1", DtoValue::Array(guild_entries)),
            ("2", DtoValue::Array(Vec::new())),
            ("3", DtoValue::Array(Vec::new())),
            ("4", DtoValue::Array(Vec::new())),
        ]);
        DtoValue::map([("1", page1), ("2", empty_group)])
    }

    pub fn get_joint_member_list(
        &self,
        target_guild_id: u64,
        fallback_player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let mut members: Vec<DtoValue> = all_players
            .values()
            .filter(|p| target_guild_id == 0 || Self::effective_guild_id(p) == target_guild_id)
            .map(|p| {
                DtoValue::map([
                    ("uid", DtoValue::from(p.uid)),
                    ("pid", DtoValue::from(p.pid.as_str())),
                    ("uname", DtoValue::from(p.uname.as_str())),
                    ("fight_force", DtoValue::from(p.fight_force())),
                    ("server_id", DtoValue::from(parse_server_id_num(&p.server_id))),
                    ("quality", DtoValue::from(p.quality.max(2))),
                    ("dress_id", DtoValue::from(p.dress_id.max(1))),
                    ("avatar_id", DtoValue::from(p.avatar_id)),
                    ("title_id", DtoValue::from(p.title_id)),
                    ("utid", DtoValue::from(p.utid.max(1))),
                    ("level", DtoValue::from(p.level)),
                ])
            })
            .collect();
        if members.is_empty() {
            members.push(DtoValue::map([
                ("uid", DtoValue::from(fallback_player.uid)),
                ("pid", DtoValue::from(fallback_player.pid.as_str())),
                ("uname", DtoValue::from(fallback_player.uname.as_str())),
                ("fight_force", DtoValue::from(fallback_player.fight_force())),
                (
                    "server_id",
                    DtoValue::from(parse_server_id_num(&fallback_player.server_id)),
                ),
                ("quality", DtoValue::from(fallback_player.quality.max(2))),
                ("dress_id", DtoValue::from(fallback_player.dress_id.max(1))),
                ("avatar_id", DtoValue::from(fallback_player.avatar_id)),
                ("title_id", DtoValue::from(fallback_player.title_id)),
                ("utid", DtoValue::from(fallback_player.utid.max(1))),
                ("level", DtoValue::from(fallback_player.level)),
            ]));
        }
        DtoValue::Array(members)
    }

    pub fn get_guild_battle_log(
        &self,
        player: &PlayerState,
        all_players: &BTreeMap<u64, PlayerState>,
    ) -> DtoValue {
        let my_gid = Self::effective_guild_id(player);
        let mut guild_user_list = Vec::new();
        let mut rival_user_list = BTreeMap::new();
        let mut user_ex_list = Vec::new();
        let mut battle_logs = Vec::new();

        for p in all_players.values() {
            let st = self.players.get(&p.uid).cloned().unwrap_or_default();
            let u_dto = Self::build_base_user_info_dto(p);
            if Self::effective_guild_id(p) == my_gid {
                guild_user_list.push(u_dto);
                user_ex_list.push(DtoValue::map([
                    ("Uid", DtoValue::from(p.uid)),
                    ("PvPKillNum", DtoValue::from(st.pvp_kills)),
                    ("PvEKillNum", DtoValue::from(st.pve_kills)),
                ]));
                for &(atk_uid, def_uid, build_id, is_atk_win, ref rid, btime) in &st.battle_logs {
                    battle_logs.push(DtoValue::map([
                        ("AtkUid", DtoValue::from(atk_uid)),
                        ("DefUid", DtoValue::from(def_uid)),
                        ("BuildId", DtoValue::from(build_id)),
                        ("IsAtkWin", DtoValue::from(is_atk_win)),
                        ("ReportId", DtoValue::from(rid.as_str())),
                        ("BattleTime", DtoValue::from(btime)),
                    ]));
                }
            } else {
                rival_user_list.insert(p.uid.to_string(), u_dto);
            }
        }

        DtoValue::map([
            ("err", DtoValue::from(0u32)),
            (
                "ret",
                DtoValue::map([
                    ("RivalUserList", DtoValue::Map(rival_user_list)),
                    ("GuildUserList", DtoValue::Array(guild_user_list)),
                    ("UserExList", DtoValue::Array(user_ex_list)),
                    ("UserBattleLogList", DtoValue::Array(battle_logs)),
                ]),
            ),
        ])
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let st = self.players.get(&uid)?;
        let is_default = !st.registered
            && !st.in_map
            && st.points == 0
            && st.dead_num == 0
            && st.free_revive_num == 0
            && st.proceed_start_time == 0
            && st.claimed_guild_gifts.is_empty()
            && st.battle_logs.is_empty();
        if is_default {
            return None;
        }
        Some(DtoValue::map([
            ("registered", DtoValue::from(st.registered)),
            ("points", DtoValue::from(st.points)),
            ("energy", DtoValue::from(st.energy)),
            ("dead_num", DtoValue::from(st.dead_num)),
            ("last_dead_time", DtoValue::from(st.last_dead_time)),
            ("free_revive_num", DtoValue::from(st.free_revive_num)),
            ("current_build_id", DtoValue::from(st.current_build_id)),
            ("proceed_start_time", DtoValue::from(st.proceed_start_time)),
            ("pvp_kills", DtoValue::from(st.pvp_kills)),
            ("pve_kills", DtoValue::from(st.pve_kills)),
            (
                "claimed_guild_gifts",
                DtoValue::Array(
                    st.claimed_guild_gifts
                        .iter()
                        .map(|k| DtoValue::from(k.as_str()))
                        .collect(),
                ),
            ),
            (
                "battle_logs",
                DtoValue::Array(
                    st.battle_logs
                        .iter()
                        .map(|(atk_uid, def_uid, build_id, is_atk_win, rid, btime)| {
                            DtoValue::map([
                                ("atk_uid", DtoValue::from(*atk_uid)),
                                ("def_uid", DtoValue::from(*def_uid)),
                                ("build_id", DtoValue::from(*build_id)),
                                ("is_atk_win", DtoValue::from(*is_atk_win)),
                                ("rid", DtoValue::from(rid.as_str())),
                                ("btime", DtoValue::from(*btime)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        let mut st = SuperMapPlayerState {
            registered: m.get("registered").and_then(DtoValue::as_bool).unwrap_or(false),
            points: m.get("points").and_then(DtoValue::as_u32).unwrap_or(0),
            energy: m.get("energy").and_then(DtoValue::as_u32).unwrap_or(100),
            dead_num: m.get("dead_num").and_then(DtoValue::as_u32).unwrap_or(0),
            last_dead_time: m.get("last_dead_time").and_then(DtoValue::as_u64).unwrap_or(0),
            free_revive_num: m.get("free_revive_num").and_then(DtoValue::as_u32).unwrap_or(0),
            current_build_id: m
                .get("current_build_id")
                .and_then(DtoValue::as_u32)
                .unwrap_or(100_601),
            proceed_start_time: m
                .get("proceed_start_time")
                .and_then(DtoValue::as_u64)
                .unwrap_or(0),
            pvp_kills: m.get("pvp_kills").and_then(DtoValue::as_u32).unwrap_or(0),
            pve_kills: m.get("pve_kills").and_then(DtoValue::as_u32).unwrap_or(0),
            ..Default::default()
        };
        if let Some(arr) = m.get("claimed_guild_gifts").and_then(DtoValue::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    st.claimed_guild_gifts.insert(s.to_owned());
                }
            }
        }
        if let Some(arr) = m.get("battle_logs").and_then(DtoValue::as_array) {
            for item in arr {
                let atk_uid = item.get("atk_uid").and_then(DtoValue::as_u64).unwrap_or(0);
                let def_uid = item.get("def_uid").and_then(DtoValue::as_u64).unwrap_or(0);
                let build_id = item.get("build_id").and_then(DtoValue::as_u32).unwrap_or(0);
                let is_atk_win = item
                    .get("is_atk_win")
                    .and_then(DtoValue::as_u32)
                    .unwrap_or(1);
                let rid = item
                    .get("rid")
                    .and_then(DtoValue::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let btime = item.get("btime").and_then(DtoValue::as_u64).unwrap_or(0);
                st.battle_logs
                    .push((atk_uid, def_uid, build_id, is_atk_win, rid, btime));
            }
        }
        self.players.insert(uid, st);
    }
}

// ============================================================================
// Section 4.4 & 4.5: Sign-In, Super Check-In, Online, Daily Quests, Achievements & EatChicken
// ============================================================================

/// Daily Sign-In (`sign.*`, `superCheckin.*`) and Online Timed Rewards (`online.*`, `openOnline.*`).
#[derive(Debug, Clone, Default)]
pub struct SignAndOnlineService {
    sign_days: BTreeMap<u64, u32>,
    last_sign_day_bucket: BTreeMap<u64, u64>,
    last_sign_timestamps: BTreeMap<u64, u64>,
    last_sign_vip_claimed: BTreeMap<u64, bool>,
    acc_sign_claimed: BTreeMap<u64, BTreeSet<u32>>,
    recharge_sign_claimed: BTreeMap<u64, BTreeSet<u32>>,
    super_checkin_days: BTreeMap<u64, BTreeMap<u32, u32>>,
    super_checkin_acc: BTreeMap<u64, u32>,
    claimed_online_tiers: BTreeMap<u64, BTreeSet<u32>>,
}

impl SignAndOnlineService {
    /// Exact tiers from decrypted `online.db` (`activity_open_online` rows `1..=5`).
    pub fn online_tier_spec(tier_id: u32) -> Option<(u64, RewardEntry)> {
        match tier_id {
            1 => Some((300, RewardEntry::Item { tid: 17002, qty: 5 })),
            2 => Some((600, RewardEntry::Copper(150_000))),
            3 => Some((600, RewardEntry::Item { tid: 17002, qty: 5 })),
            4 => Some((900, RewardEntry::Item { tid: 22202, qty: 2 })),
            5 => Some((1200, RewardEntry::Item { tid: 22102, qty: 2 })),
            _ => None,
        }
    }

    /// Returns `sign.getInfo` / `tmSign.getInfo` fixing all 4 Sign-In bugs (`Section 4.4`):
    /// includes `level_sign = 0`, `last_sign_vip_multi`, `month_sign_num`, `va_sign`, and real `last_sign_time`!
    pub fn get_sign_info(&self, uid: u64, now_ts: u64) -> DtoValue {
        self.get_sign_info_with_recharge(uid, 0, now_ts)
    }

    pub fn get_sign_info_with_recharge(
        &self,
        uid: u64,
        recharge_nb: u64,
        now_ts: u64,
    ) -> DtoValue {
        let day_bucket = now_ts / 86_400;
        let signed_today = self.last_sign_day_bucket.get(&uid).copied() == Some(day_bucket);
        let sign_num = self.sign_days.get(&uid).copied().unwrap_or(0);
        let last_sign_ts = self.last_sign_timestamps.get(&uid).copied().unwrap_or(0);
        let vip_claimed = self.last_sign_vip_claimed.get(&uid).copied().unwrap_or(false);
        let vip_multi_int = if vip_claimed { 1u32 } else { 0u32 };

        let va_sign: Vec<DtoValue> = (1..=sign_num).map(DtoValue::from).collect();
        let mut va_recharge_sign = BTreeMap::new();
        for tier in [8u32, 40, 100] {
            if recharge_nb >= u64::from(tier) {
                va_recharge_sign.insert(tier.to_string(), DtoValue::from(false));
            }
        }
        if let Some(claimed) = self.recharge_sign_claimed.get(&uid) {
            for &tier in claimed {
                va_recharge_sign.insert(tier.to_string(), DtoValue::from(true));
            }
        }

        DtoValue::map([
            ("uid", DtoValue::from(uid)),
            ("sign_num", DtoValue::from(sign_num)),
            ("month_sign_num", DtoValue::from(sign_num)),
            ("signed_today", DtoValue::from(signed_today)),
            ("level_sign", DtoValue::from(0u32)),
            ("level_recharge", DtoValue::from(1u32)),
            ("last_sign_vip_multi", DtoValue::from(vip_multi_int)),
            ("vip_multi", DtoValue::from(vip_multi_int)),
            ("rechargeRmb", DtoValue::from(0u32)),
            ("today_gold_all", DtoValue::from(0u32)),
            ("va_sign", DtoValue::Array(va_sign)),
            ("va_recharge_sign", DtoValue::Map(va_recharge_sign)),
            ("recharge_sign_num", DtoValue::from(0u32)),
            ("sign_time", DtoValue::from(last_sign_ts)),
            ("last_sign_time", DtoValue::from(last_sign_ts)),
            ("last_recharge_sign_time", DtoValue::from(0u64)),
            ("vip_sign_time", DtoValue::from(0u64)),
        ])
    }

    /// Signs in today (`sign.signToday` / `sign.gainNormalSignReward`), emitting `vip_multi = false`
    /// so `SignInProxy.lua` & `ActivitySignInProxy.lua` (`if b.vip_multi == false`) never double-render normal rewards!
    pub fn sign_today(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let day_bucket = now_ts / 86_400;
        if self.last_sign_day_bucket.get(&player.uid).copied() == Some(day_bucket) {
            return Err("already_signed_today");
        }
        let cur_day = self.sign_days.get(&player.uid).copied().unwrap_or(0) + 1;
        let rewards = [
            RewardEntry::Gold(50 + i64::from(cur_day) * 10),
            RewardEntry::Copper(50_000),
        ];
        let pushes = grant_rewards_to_player(player, &rewards, now_ts)?;
        self.sign_days.insert(player.uid, cur_day);
        self.last_sign_day_bucket.insert(player.uid, day_bucket);
        self.last_sign_timestamps.insert(player.uid, now_ts);
        self.last_sign_vip_claimed.insert(player.uid, false);
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("sign_num", DtoValue::from(cur_day)),
                ("month_sign_num", DtoValue::from(cur_day)),
                ("last_sign_time", DtoValue::from(now_ts)),
                ("vip_multi", DtoValue::from(false)),
            ]),
            pushes,
        ))
    }

    pub fn gain_normal_sign_reward(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.sign_today(player, now_ts)
    }

    /// Claims cumulative sign-in milestone reward (`sign.gainAccSignReward`).
    pub fn gain_acc_sign_reward(
        &mut self,
        player: &mut PlayerState,
        req_days: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let cur_days = self.sign_days.get(&player.uid).copied().unwrap_or(0);
        if req_days == 0 || cur_days < req_days {
            return Err("sign_days_not_enough");
        }
        if self
            .acc_sign_claimed
            .get(&player.uid)
            .is_some_and(|set| set.contains(&req_days))
        {
            return Err("acc_reward_already_claimed");
        }
        let pushes = grant_rewards_to_player(
            player,
            &[
                RewardEntry::Gold(100),
                RewardEntry::Item { tid: 16012, qty: 1 },
            ],
            now_ts,
        )?;
        self.acc_sign_claimed
            .entry(player.uid)
            .or_default()
            .insert(req_days);
        Ok((DtoValue::map([("ret", DtoValue::from("ok"))]), pushes))
    }

    /// Claims VIP double bonus after signing today (`sign.gainVipSignReward`).
    pub fn gain_vip_sign_reward(
        &mut self,
        player: &mut PlayerState,
        req_vip: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let day_bucket = now_ts / 86_400;
        if self.last_sign_day_bucket.get(&player.uid).copied() != Some(day_bucket) {
            return Err("not_signed_today");
        }
        if player.vip < req_vip.max(1) {
            return Err("vip_not_enough");
        }
        if self
            .last_sign_vip_claimed
            .get(&player.uid)
            .copied()
            .unwrap_or(false)
        {
            return Err("vip_bonus_already_claimed");
        }
        let cur_day = self.sign_days.get(&player.uid).copied().unwrap_or(1);
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(50 + i64::from(cur_day) * 10)],
            now_ts,
        )?;
        self.last_sign_vip_claimed.insert(player.uid, true);
        Ok((DtoValue::map([("ret", DtoValue::from("ok"))]), pushes))
    }

    /// Claims luxury recharge sign-in reward (`sign.gainRechargeSignReward`).
    pub fn gain_recharge_sign_reward(
        &mut self,
        player: &mut PlayerState,
        charge_tier: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if charge_tier == 0 {
            return Err("invalid_charge_tier");
        }
        if self
            .recharge_sign_claimed
            .get(&player.uid)
            .is_some_and(|set| set.contains(&charge_tier))
        {
            return Err("already_claimed");
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(100), RewardEntry::Item { tid: 22102, qty: 2 }],
            now_ts,
        )?;
        self.recharge_sign_claimed
            .entry(player.uid)
            .or_default()
            .insert(charge_tier);
        Ok((DtoValue::map([("ret", DtoValue::from("ok"))]), pushes))
    }

    // --- Super Check-In (`superCheckin.*`, `SuperCheckInData.lua` & `SuperCheckInProxy.lua`) ---

    pub fn get_super_checkin_info(&self, uid: u64, now_ts: u64) -> DtoValue {
        let cur_day = (((now_ts / 86_400) % 30) + 1) as u32;
        let acc_num = self.super_checkin_acc.get(&uid).copied().unwrap_or(0);
        let mut va_sign = BTreeMap::new();
        if let Some(days) = self.super_checkin_days.get(&uid) {
            for (&d, &state) in days {
                va_sign.insert(d.to_string(), DtoValue::from(state));
            }
        }
        DtoValue::map([
            ("cur_day", DtoValue::from(cur_day)),
            ("acc_num", DtoValue::from(acc_num)),
            ("va_sign", DtoValue::Map(va_sign)),
            ("va_reward", DtoValue::Array(Vec::new())),
        ])
    }

    pub fn super_checkin_sign(
        &mut self,
        player: &mut PlayerState,
        day: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if !(1..=30).contains(&day) {
            return Err("invalid_day");
        }
        let cur_day = (((now_ts / 86_400) % 30) + 1) as u32;
        if self
            .super_checkin_days
            .get(&player.uid)
            .is_some_and(|days| days.contains_key(&day))
        {
            return Err("already_checked_in");
        }
        let mut staged_player = player.clone();
        let mut pushes = Vec::new();
        let state = if day < cur_day {
            if staged_player.gold < 20 {
                return Err("not_enough_gold");
            }
            staged_player.gold -= 20;
            pushes.push(PlayerState::build_user_update_push(
                [("gold", DtoValue::from(staged_player.gold))],
                now_ts,
            ));
            2u32 // complement sign
        } else {
            1u32 // normal sign
        };
        pushes.extend(grant_rewards_to_player(
            &mut staged_player,
            &[RewardEntry::Gold(50), RewardEntry::Copper(30_000)],
            now_ts,
        )?);
        *player = staged_player;
        self.super_checkin_days
            .entry(player.uid)
            .or_default()
            .insert(day, state);
        Ok((DtoValue::map([("ret", DtoValue::from("ok"))]), pushes))
    }

    pub fn super_checkin_fetch_reward(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(150), RewardEntry::Item { tid: 16012, qty: 1 }],
            now_ts,
        )?;
        let acc = self.super_checkin_acc.entry(player.uid).or_insert(0);
        *acc += 1;
        Ok((DtoValue::map([("ret", DtoValue::from("ok"))]), pushes))
    }

    // --- Online Rewards (`online.*` & `openOnline.*`, `ActOnlineData.lua` & `OnlineOpenProxy.lua`) ---

    /// Returns `{ step, begin_time, va_fetched = [], online_time, received = [], count_down }`
    /// so `#self.va_fetched` in `ActOnlineData.lua:69` NEVER throws a nil-length crash!
    pub fn get_online_info(&self, player: &PlayerState) -> DtoValue {
        let claimed_set = self.claimed_online_tiers.get(&player.uid);
        let claimed: Vec<DtoValue> = claimed_set
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let step = claimed.len() as u32;
        let next_tier_secs = Self::online_tier_spec(step + 1).map_or(0, |(secs, _)| secs);
        let count_down = next_tier_secs.saturating_sub(player.online_accum_secs);

        DtoValue::map([
            ("step", DtoValue::from(step)),
            ("begin_time", DtoValue::from(player.execution_time)),
            ("last_login_time", DtoValue::from(player.execution_time)),
            ("total_online_time", DtoValue::from(player.online_accum_secs)),
            ("accum_online_secs", DtoValue::from(player.online_accum_secs)),
            ("online_time", DtoValue::from(player.online_accum_secs)),
            ("count_down", DtoValue::from(count_down)),
            ("va_fetched", DtoValue::Array(claimed.clone())),
            ("claimed_ids", DtoValue::Array(claimed.clone())),
            ("received", DtoValue::Array(claimed)),
        ])
    }

    pub fn fetch_online_reward(
        &mut self,
        player: &mut PlayerState,
        tier_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let (req_secs, entry) = Self::online_tier_spec(tier_id).ok_or("invalid_online_tier")?;
        if player.online_accum_secs < req_secs {
            return Err("online_time_not_enough");
        }
        if self
            .claimed_online_tiers
            .get(&player.uid)
            .is_some_and(|claimed| claimed.contains(&tier_id))
        {
            return Err("online_tier_already_claimed");
        }
        let pushes = grant_rewards_to_player(player, &[entry], now_ts)?;
        self.claimed_online_tiers
            .entry(player.uid)
            .or_default()
            .insert(tier_id);
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("id", DtoValue::from(tier_id)),
            ]),
            pushes,
        ))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let sign_days = self.sign_days.get(&uid).copied().unwrap_or(0);
        let day_bucket = self.last_sign_day_bucket.get(&uid).copied().unwrap_or(0);
        let last_ts = self.last_sign_timestamps.get(&uid).copied().unwrap_or(0);
        let vip_claimed = self.last_sign_vip_claimed.get(&uid).copied().unwrap_or(false);
        let acc_sign: Vec<DtoValue> = self
            .acc_sign_claimed
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let rec_sign: Vec<DtoValue> = self
            .recharge_sign_claimed
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let super_days: BTreeMap<String, DtoValue> = self
            .super_checkin_days
            .get(&uid)
            .map(|m| {
                m.iter()
                    .map(|(&k, &v)| (k.to_string(), DtoValue::from(v)))
                    .collect()
            })
            .unwrap_or_default();
        let super_acc = self.super_checkin_acc.get(&uid).copied().unwrap_or(0);
        let online_tiers: Vec<DtoValue> = self
            .claimed_online_tiers
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();

        if sign_days == 0
            && day_bucket == 0
            && last_ts == 0
            && !vip_claimed
            && acc_sign.is_empty()
            && rec_sign.is_empty()
            && super_days.is_empty()
            && super_acc == 0
            && online_tiers.is_empty()
        {
            return None;
        }

        Some(DtoValue::map([
            ("sign_days", DtoValue::from(sign_days)),
            ("day_bucket", DtoValue::from(day_bucket)),
            ("last_ts", DtoValue::from(last_ts)),
            ("vip_claimed", DtoValue::Bool(vip_claimed)),
            ("acc_sign", DtoValue::Array(acc_sign)),
            ("rec_sign", DtoValue::Array(rec_sign)),
            ("super_days", DtoValue::Map(super_days)),
            ("super_acc", DtoValue::from(super_acc)),
            ("online_tiers", DtoValue::Array(online_tiers)),
        ]))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        if let Some(v) = m.get("sign_days").and_then(DtoValue::as_u32) {
            if v > 0 {
                self.sign_days.insert(uid, v);
            }
        }
        if let Some(v) = m.get("day_bucket").and_then(DtoValue::as_u64) {
            if v > 0 {
                self.last_sign_day_bucket.insert(uid, v);
            }
        }
        if let Some(v) = m.get("last_ts").and_then(DtoValue::as_u64) {
            if v > 0 {
                self.last_sign_timestamps.insert(uid, v);
            }
        }
        if let Some(v) = m.get("vip_claimed").and_then(DtoValue::as_bool) {
            self.last_sign_vip_claimed.insert(uid, v);
        }
        if let Some(arr) = m.get("acc_sign").and_then(DtoValue::as_array) {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.acc_sign_claimed.insert(uid, set);
            }
        }
        if let Some(arr) = m.get("rec_sign").and_then(DtoValue::as_array) {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.recharge_sign_claimed.insert(uid, set);
            }
        }
        if let Some(sm) = m.get("super_days").and_then(DtoValue::as_map) {
            let mut map = BTreeMap::new();
            for (k, v) in sm {
                if let (Ok(day), Some(st)) = (k.parse::<u32>(), v.as_u32()) {
                    map.insert(day, st);
                }
            }
            if !map.is_empty() {
                self.super_checkin_days.insert(uid, map);
            }
        }
        if let Some(v) = m.get("super_acc").and_then(DtoValue::as_u32) {
            if v > 0 {
                self.super_checkin_acc.insert(uid, v);
            }
        }
        if let Some(arr) = m.get("online_tiers").and_then(DtoValue::as_array) {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.claimed_online_tiers.insert(uid, set);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DailyTaskProgress {
    /// `0` = in progress, `1` = claimable, `2` = completed/claimed (`TaskConsts`).
    pub status: u32,
    pub num: u32,
    pub target: u32,
    pub score: u32,
}

/// Daily Quests & Main Tasks Engine (`DayTaskData.lua`, `TaskData.lua`, `TaskProxy.lua`, `dailytask.*`, `task.*`).
#[derive(Debug, Clone, Default)]
pub struct DailyTaskEngine {
    tasks: BTreeMap<u64, BTreeMap<u32, DailyTaskProgress>>,
    active_points: BTreeMap<u64, u32>,
    claimed_score_boxes: BTreeMap<u64, BTreeSet<u32>>,
    completed_main_tasks: BTreeMap<u64, BTreeSet<u32>>,
}

impl DailyTaskEngine {
    fn ensure_seeded(&mut self, uid: u64) {
        let map = self.tasks.entry(uid).or_default();
        if map.is_empty() {
            // Seed starter daily quests (`1`: Clear 1 Copy, `2`: Tavern Recruit 1, `3`: Arena 1)
            map.insert(
                1,
                DailyTaskProgress {
                    status: 1,
                    num: 1,
                    target: 1,
                    score: 20,
                },
            );
            map.insert(
                2,
                DailyTaskProgress {
                    status: 1,
                    num: 1,
                    target: 1,
                    score: 20,
                },
            );
            map.insert(
                3,
                DailyTaskProgress {
                    status: 0,
                    num: 0,
                    target: 1,
                    score: 20,
                },
            );
        }
    }

    pub fn record_progress(&mut self, uid: u64, task_id: u32, add_num: u32, target: u32) {
        self.ensure_seeded(uid);
        let entry = self
            .tasks
            .entry(uid)
            .or_default()
            .entry(task_id)
            .or_insert(DailyTaskProgress {
                status: 0,
                num: 0,
                target: target.max(1),
                score: 20,
            });
        if entry.status < 2 {
            entry.num = entry.num.saturating_add(add_num);
            if entry.num >= entry.target.max(1) {
                entry.status = 1;
            }
        }
    }

    /// Returns `dailytask.getInfo` / `tmDailytask.getInfo` matching `DayTaskData:parseData` (`DayTaskData.lua:95-125`).
    pub fn get_info(&mut self, player: &PlayerState) -> DtoValue {
        self.ensure_seeded(player.uid);
        let point = self.active_points.get(&player.uid).copied().unwrap_or(0);
        let mut dailytask_map = BTreeMap::new();
        let mut va_active_task = BTreeMap::new();
        for (&tid, prog) in &self.tasks[&player.uid] {
            dailytask_map.insert(
                tid.to_string(),
                DtoValue::map([
                    ("status", DtoValue::from(prog.status)),
                    ("num", DtoValue::from(prog.num)),
                ]),
            );
            va_active_task.insert(tid.to_string(), DtoValue::from(prog.num));
        }
        let mut va_receive_point = BTreeMap::new();
        let mut va_active_reward = Vec::new();
        if let Some(boxes) = self.claimed_score_boxes.get(&player.uid) {
            for &sc in boxes {
                va_receive_point.insert(sc.to_string(), DtoValue::from(1u32));
                va_active_reward.push(DtoValue::from(sc));
            }
        }
        DtoValue::map([
            ("point", DtoValue::from(point)),
            ("active_point", DtoValue::from(point)),
            ("super_checkin_score", DtoValue::from(point)),
            ("level", DtoValue::from(player.level.max(1))),
            ("va_receive_point", DtoValue::Map(va_receive_point)),
            (
                "va_active",
                DtoValue::map([
                    ("task", DtoValue::Map(va_active_task)),
                    ("reward", DtoValue::Array(va_active_reward)),
                ]),
            ),
            ("dailytask", DtoValue::Map(dailytask_map)),
        ])
    }

    /// Claims a completed daily quest (`dailytask.receiveTask` / `CS_DAYTASK_COMPLETE`, `args = [taskId]`).
    pub fn receive_task(
        &mut self,
        player: &mut PlayerState,
        task_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.ensure_seeded(player.uid);
        let gained_score = {
            let prog = self
                .tasks
                .get(&player.uid)
                .and_then(|m| m.get(&task_id))
                .ok_or("task_not_found")?;
            if prog.status == 2 {
                return Err("task_already_claimed");
            }
            if prog.num < prog.target {
                return Err("task_not_finished");
            }
            prog.score.max(20)
        };
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(20), RewardEntry::Copper(20_000)],
            now_ts,
        )?;
        if let Some(prog) = self
            .tasks
            .get_mut(&player.uid)
            .and_then(|m| m.get_mut(&task_id))
        {
            prog.status = 2;
        }
        let new_pts = {
            let p = self.active_points.entry(player.uid).or_insert(0);
            *p += gained_score;
            *p
        };
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("active_point", DtoValue::from(new_pts)),
            ]),
            pushes,
        ))
    }

    /// Claims an active-point chest (`dailytask.receiveActivePoint`, `args = [scoreThreshold]`).
    pub fn receive_active_point(
        &mut self,
        player: &mut PlayerState,
        score_threshold: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let cur_pts = self.active_points.get(&player.uid).copied().unwrap_or(0);
        if score_threshold == 0 || cur_pts < score_threshold {
            return Err("active_point_not_enough");
        }
        if self
            .claimed_score_boxes
            .get(&player.uid)
            .is_some_and(|s| s.contains(&score_threshold))
        {
            return Err("box_already_claimed");
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(50), RewardEntry::Item { tid: 22102, qty: 1 }],
            now_ts,
        )?;
        self.claimed_score_boxes
            .entry(player.uid)
            .or_default()
            .insert(score_threshold);
        Ok((DtoValue::from("ok"), pushes))
    }

    /// One-key claims all finished daily quests and eligible score boxes (`dailytask.receiveAllTask`).
    pub fn receive_all_task(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.ensure_seeded(player.uid);
        let mut staged_tasks = self.tasks.get(&player.uid).cloned().unwrap_or_default();
        let mut claimed_tasks = 0u32;
        let mut added_score = 0u32;
        for prog in staged_tasks.values_mut() {
            if prog.status < 2 && prog.num >= prog.target {
                prog.status = 2;
                claimed_tasks += 1;
                added_score += prog.score.max(20);
            }
        }
        let total_pts = self
            .active_points
            .get(&player.uid)
            .copied()
            .unwrap_or(0)
            + added_score;
        let mut claimed_boxes = 0u32;
        let mut staged_boxes = self
            .claimed_score_boxes
            .get(&player.uid)
            .cloned()
            .unwrap_or_default();
        for step in [20u32, 40, 60, 80, 100, 120] {
            if total_pts >= step && staged_boxes.insert(step) {
                claimed_boxes += 1;
            }
        }
        let total_gold = i64::from(claimed_tasks * 20 + claimed_boxes * 50);
        let pushes = if total_gold > 0 {
            grant_rewards_to_player(
                player,
                &[
                    RewardEntry::Gold(total_gold),
                    RewardEntry::Copper(i64::from(claimed_tasks) * 20_000),
                ],
                now_ts,
            )?
        } else {
            Vec::new()
        };
        self.tasks.insert(player.uid, staged_tasks);
        self.active_points.insert(player.uid, total_pts);
        self.claimed_score_boxes.insert(player.uid, staged_boxes);
        Ok((
            DtoValue::map([
                ("ret", DtoValue::from("ok")),
                ("active_point", DtoValue::from(total_pts)),
            ]),
            pushes,
        ))
    }

    /// Returns `task.getAllTask` / `tmTask.getAllTask` (`TaskData:parseData`).
    pub fn get_all_main_tasks(&self, uid: u64) -> DtoValue {
        let completed: Vec<DtoValue> = self
            .completed_main_tasks
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let _ = completed;
        DtoValue::Map(BTreeMap::new())
    }

    pub fn complete_main_task(
        &mut self,
        player: &mut PlayerState,
        task_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if task_id == 0 {
            return Err("invalid_task_id");
        }
        if self
            .completed_main_tasks
            .get(&player.uid)
            .is_some_and(|s| s.contains(&task_id))
        {
            return Err("task_already_completed");
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(50), RewardEntry::Copper(25_000)],
            now_ts,
        )?;
        self.completed_main_tasks
            .entry(player.uid)
            .or_default()
            .insert(task_id);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let tasks_map: BTreeMap<String, DtoValue> = self
            .tasks
            .get(&uid)
            .map(|m| {
                m.iter()
                    .map(|(&tid, p)| {
                        (
                            tid.to_string(),
                            DtoValue::array([
                                DtoValue::from(p.status),
                                DtoValue::from(p.num),
                                DtoValue::from(p.target),
                                DtoValue::from(p.score),
                            ]),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let active_pt = self.active_points.get(&uid).copied().unwrap_or(0);
        let boxes: Vec<DtoValue> = self
            .claimed_score_boxes
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let main_tasks: Vec<DtoValue> = self
            .completed_main_tasks
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        if tasks_map.is_empty() && active_pt == 0 && boxes.is_empty() && main_tasks.is_empty() {
            return None;
        }
        Some(DtoValue::map([
            ("tasks", DtoValue::Map(tasks_map)),
            ("active_points", DtoValue::from(active_pt)),
            ("claimed_boxes", DtoValue::Array(boxes)),
            ("completed_main", DtoValue::Array(main_tasks)),
        ]))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        if let Some(tm) = m.get("tasks").and_then(DtoValue::as_map) {
            let mut map = BTreeMap::new();
            for (k, v) in tm {
                if let (Ok(tid), Some(arr)) = (k.parse::<u32>(), v.as_array()) {
                    if arr.len() >= 4 {
                        map.insert(
                            tid,
                            DailyTaskProgress {
                                status: arr[0].as_u32().unwrap_or(0),
                                num: arr[1].as_u32().unwrap_or(0),
                                target: arr[2].as_u32().unwrap_or(1),
                                score: arr[3].as_u32().unwrap_or(0),
                            },
                        );
                    }
                }
            }
            if !map.is_empty() {
                self.tasks.insert(uid, map);
            }
        }
        if let Some(v) = m.get("active_points").and_then(DtoValue::as_u32) {
            if v > 0 {
                self.active_points.insert(uid, v);
            }
        }
        if let Some(arr) = m.get("claimed_boxes").and_then(DtoValue::as_array) {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.claimed_score_boxes.insert(uid, set);
            }
        }
        if let Some(arr) = m.get("completed_main").and_then(DtoValue::as_array) {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.completed_main_tasks.insert(uid, set);
            }
        }
    }
}

/// Achievements Engine (`AchievementData.lua`, `AchievementProxy.lua`, `achievements.*` / `tmAchievements.*`).
#[derive(Debug, Clone, Default)]
pub struct AchievementEngine {
    /// `uid -> (achieve_id -> (progress, reward_send))`
    progress: BTreeMap<u64, BTreeMap<u32, (u32, u32)>>,
    points: BTreeMap<u64, u32>,
    claimed_boxes: BTreeMap<u64, BTreeSet<u32>>,
}

impl AchievementEngine {
    pub fn record_achievement(&mut self, uid: u64, achieve_id: u32, progress_val: u32) {
        let entry = self
            .progress
            .entry(uid)
            .or_default()
            .entry(achieve_id)
            .or_insert((0, 0));
        entry.0 = entry.0.max(progress_val);
    }

    /// Returns `achievements.getShowAchievements` (`AchievementData:parseData`).
    pub fn get_show_achievements(&mut self, uid: u64) -> DtoValue {
        let map = self.progress.entry(uid).or_default();
        if map.is_empty() {
            // Seed with a valid achievement.db ID (100001); ID 1 does not exist in achievement.db.
            map.insert(100_001, (1, 0));
        }
        let achievements_arr: Vec<DtoValue> = map
            .iter()
            .map(|(&aid, &(data, reward_send))| {
                DtoValue::map([
                    ("achieve_id", DtoValue::from(aid)),
                    ("data", DtoValue::from(data)),
                    ("reward_send", DtoValue::from(reward_send)),
                ])
            })
            .collect();
        let have_receive: Vec<DtoValue> = self
            .claimed_boxes
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        let point = self.points.get(&uid).copied().unwrap_or(0);

        DtoValue::map([
            ("point", DtoValue::from(point)),
            ("achievements", DtoValue::Array(achievements_arr)),
            ("have_receive", DtoValue::Array(have_receive)),
        ])
    }

    pub fn get_point_reward_info(&self, uid: u64) -> DtoValue {
        let have_receive: Vec<DtoValue> = self
            .claimed_boxes
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        DtoValue::Array(have_receive)
    }

    pub fn receive_achievement_prize(
        &mut self,
        player: &mut PlayerState,
        achieve_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if achieve_id == 0 {
            return Err("invalid_achieve_id");
        }
        if self
            .progress
            .get(&player.uid)
            .and_then(|m| m.get(&achieve_id))
            .is_some_and(|e| e.1 == 1)
        {
            return Err("achievement_already_claimed");
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(100), RewardEntry::Copper(50_000)],
            now_ts,
        )?;
        let entry = self
            .progress
            .entry(player.uid)
            .or_default()
            .entry(achieve_id)
            .or_insert((1, 0));
        entry.1 = 1;
        *self.points.entry(player.uid).or_insert(0) += 10;
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn receive_achievement_point_prize(
        &mut self,
        player: &mut PlayerState,
        box_id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if box_id == 0 {
            return Err("invalid_box_id");
        }
        if self
            .claimed_boxes
            .get(&player.uid)
            .is_some_and(|s| s.contains(&box_id))
        {
            return Err("box_already_claimed");
        }
        let pushes = grant_rewards_to_player(
            player,
            &[RewardEntry::Gold(150), RewardEntry::Item { tid: 16012, qty: 2 }],
            now_ts,
        )?;
        self.claimed_boxes
            .entry(player.uid)
            .or_default()
            .insert(box_id);
        Ok((DtoValue::from("ok"), pushes))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let prog_map: BTreeMap<String, DtoValue> = self
            .progress
            .get(&uid)
            .map(|m| {
                m.iter()
                    .map(|(&aid, &(data, reward_send))| {
                        (
                            aid.to_string(),
                            DtoValue::array([DtoValue::from(data), DtoValue::from(reward_send)]),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let pts = self.points.get(&uid).copied().unwrap_or(0);
        let boxes: Vec<DtoValue> = self
            .claimed_boxes
            .get(&uid)
            .map(|s| s.iter().copied().map(DtoValue::from).collect())
            .unwrap_or_default();
        if prog_map.is_empty() && pts == 0 && boxes.is_empty() {
            return None;
        }
        Some(DtoValue::map([
            ("progress", DtoValue::Map(prog_map)),
            ("points", DtoValue::from(pts)),
            ("claimed_boxes", DtoValue::Array(boxes)),
        ]))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        if let Some(pm) = m.get("progress").and_then(DtoValue::as_map) {
            let mut map = BTreeMap::new();
            for (k, v) in pm {
                if let (Ok(aid), Some(arr)) = (k.parse::<u32>(), v.as_array()) {
                    if arr.len() >= 2 {
                        map.insert(
                            aid,
                            (arr[0].as_u32().unwrap_or(0), arr[1].as_u32().unwrap_or(0)),
                        );
                    }
                }
            }
            if !map.is_empty() {
                self.progress.insert(uid, map);
            }
        }
        if let Some(v) = m.get("points").and_then(DtoValue::as_u32) {
            if v > 0 {
                self.points.insert(uid, v);
            }
        }
        if let Some(arr) = m.get("claimed_boxes").and_then(DtoValue::as_array) {
            let set: BTreeSet<u32> = arr.iter().filter_map(DtoValue::as_u32).collect();
            if !set.is_empty() {
                self.claimed_boxes.insert(uid, set);
            }
        }
    }
}

/// Stamina Supply Banquet Service (`eatChicken.*` / `tmEatChicken.*` — `ActChickenData.lua`, `ActivityChickenProxy.lua`, `chicken.json`).
#[derive(Debug, Clone, Default)]
pub struct EatChickenService {
    /// Tracks `(uid, day_bucket, window_slot)` already claimed.
    eaten_slots: BTreeSet<(u64, u64, u32)>,
}

impl EatChickenService {
    pub const EXEC_GAIN: u32 = 50;
    pub const ENERGY_GAIN: u32 = 10;
    pub const BONUS_GOLD: i64 = 50;

    /// Maps a Unix timestamp to banquet window `1` (`12..14h`), `2` (`18..20h`), `3` (`21..23h`), or `0` (fallback).
    pub fn window_for_timestamp(now_ts: u64) -> u32 {
        let sec_of_day = now_ts % 86_400;
        let hour = sec_of_day / 3_600;
        match hour {
            12..=13 => 1,
            18..=19 => 2,
            21..=22 => 3,
            _ => 0,
        }
    }

    /// Returns `eatChicken.getInfo` (`ActChickenData:parseData`: `self.isEat = data` boolean — NEVER `{}`!).
    pub fn get_info(&self, uid: u64, now_ts: u64) -> DtoValue {
        let day_bucket = now_ts / 86_400;
        let slot = Self::window_for_timestamp(now_ts).max(1);
        let can_eat = !self.eaten_slots.contains(&(uid, day_bucket, slot));
        DtoValue::Bool(can_eat)
    }

    /// Claims stamina supply (`eatChicken.eat`, `ActivityChickenProxy:onEat`), granting `+50` execution,
    /// `+10` vitality/energy, and `+50` gold drop per `chicken.json`!
    pub fn eat_chicken(
        &mut self,
        player: &mut PlayerState,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        let day_bucket = now_ts / 86_400;
        let slot = Self::window_for_timestamp(now_ts).max(1);
        if !self.eaten_slots.insert((player.uid, day_bucket, slot)) {
            return Err("already_eaten");
        }

        player.execution = player.execution.saturating_add(Self::EXEC_GAIN);
        player.execution_time = now_ts;
        player.energy = player.energy.saturating_add(Self::ENERGY_GAIN);
        player.energy_time = now_ts;
        player.gold = player.gold.saturating_add(Self::BONUS_GOLD);

        let pushes = vec![PlayerState::build_user_update_push(
            [
                ("execution", DtoValue::from(player.execution)),
                ("execution_time", DtoValue::from(player.execution_time)),
                ("energy", DtoValue::from(player.energy)),
                ("energy_time", DtoValue::from(player.energy_time)),
                ("gold", DtoValue::from(player.gold)),
            ],
            now_ts,
        )];

        let drop = DtoValue::map([
            ("execution", DtoValue::from(Self::EXEC_GAIN)),
            ("energy", DtoValue::from(Self::ENERGY_GAIN)),
            ("gold", DtoValue::from(Self::BONUS_GOLD)),
        ]);
        let ret = DtoValue::map([
            ("ret", DtoValue::from("ok")),
            ("power", DtoValue::from(Self::EXEC_GAIN)),
            ("vit", DtoValue::from(Self::ENERGY_GAIN)),
            ("drop", drop),
        ]);
        Ok((ret, pushes))
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let slots: Vec<DtoValue> = self
            .eaten_slots
            .iter()
            .filter(|&&(u, _, _)| u == uid)
            .map(|&(_, day, slot)| DtoValue::array([DtoValue::from(day), DtoValue::from(slot)]))
            .collect();
        if slots.is_empty() {
            return None;
        }
        Some(DtoValue::Array(slots))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(arr) = data.as_array() else {
            return;
        };
        for item in arr {
            if let Some(pair) = item.as_array() {
                if pair.len() >= 2 {
                    if let (Some(day), Some(slot)) = (pair[0].as_u64(), pair[1].as_u32()) {
                        self.eaten_slots.insert((uid, day, slot));
                    }
                }
            }
        }
    }
}

// ============================================================================
// Section 4.6: FindBack / Recover Missed Daily Rewards (`recoverReward.*`)
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct RecoverRewardSpec {
    id: u32,
    gold_cost: u64,
    copper_cost: u64,
    percentage: u64,
    rewards: &'static [(u32, u32, u64)],
}

const RECOVER_REWARD_SPECS: &[RecoverRewardSpec] = &[
    RecoverRewardSpec {
        id: 1,
        gold_cost: 20,
        copper_cost: 100_000,
        percentage: 8_000,
        rewards: &[(9, 0, 700), (4, 15005, 70)],
    },
    RecoverRewardSpec {
        id: 2,
        gold_cost: 20,
        copper_cost: 100_000,
        percentage: 8_000,
        rewards: &[(1, 0, 50_000), (4, 17002, 2)],
    },
    RecoverRewardSpec {
        id: 3,
        gold_cost: 50,
        copper_cost: 200_000,
        percentage: 8_000,
        rewards: &[(10, 0, 1_000), (4, 19002, 2)],
    },
    RecoverRewardSpec {
        id: 4,
        gold_cost: 20,
        copper_cost: 100_000,
        percentage: 8_000,
        rewards: &[(14, 0, 60)],
    },
    RecoverRewardSpec {
        id: 5,
        gold_cost: 20,
        copper_cost: 100_000,
        percentage: 8_000,
        rewards: &[(9, 0, 1_000), (6, 0, 1_000), (4, 15005, 40)],
    },
    RecoverRewardSpec {
        id: 6,
        gold_cost: 50,
        copper_cost: 200_000,
        percentage: 8_000,
        rewards: &[(20, 0, 500), (1, 0, 100_000)],
    },
    RecoverRewardSpec {
        id: 7,
        gold_cost: 20,
        copper_cost: 100_000,
        percentage: 8_000,
        rewards: &[(19, 0, 500), (4, 16012, 1)],
    },
];

#[derive(Debug, Clone, Default)]
struct FindBackPlayerState {
    seeded: bool,
    last_day: u64,
    counts: BTreeMap<u32, u32>,
}

/// Resource Find-Back Engine (`FindBackData.lua`, `FindBackProxy.lua`, `recover_rewards.db`).
#[derive(Debug, Clone, Default)]
pub struct FindBackEngine {
    players: BTreeMap<u64, FindBackPlayerState>,
}

impl FindBackEngine {
    fn spec_for_id(id: u32) -> Option<&'static RecoverRewardSpec> {
        RECOVER_REWARD_SPECS.iter().find(|s| s.id == id)
    }

    fn scale_qty(qty: u64, recover_type: u32, percentage: u64) -> u64 {
        if recover_type == 2 {
            (qty.saturating_mul(percentage).saturating_add(9_999)) / 10_000
        } else {
            qty
        }
    }

    fn ensure_player_state(&mut self, player: &PlayerState, now_ts: u64) -> &mut FindBackPlayerState {
        let now_day = now_ts / 86_400;
        let st = self.players.entry(player.uid).or_default();
        if !st.seeded {
            if player.level >= 30 {
                st.seeded = true;
                st.last_day = now_day;
                for &id in &[1u32, 4, 5] {
                    st.counts.entry(id).or_insert(1);
                }
            }
            return st;
        }
        if now_day > st.last_day {
            let missed = (now_day - st.last_day).min(3) as u32;
            st.last_day = now_day;
            for &id in &[1u32, 4, 5] {
                let entry = st.counts.entry(id).or_insert(0);
                *entry = (*entry).saturating_add(missed).min(3);
            }
        }
        st
    }

    /// Returns `recoverReward.getInfo` (`[{ id, num, reward: [[pt, tid, qty], ...] }, ...]`).
    pub fn get_info(&mut self, player: &PlayerState, now_ts: u64) -> DtoValue {
        let st = self.ensure_player_state(player, now_ts);
        let mut out = Vec::new();
        for (&id, &num) in &st.counts {
            if num == 0 {
                continue;
            }
            if let Some(spec) = Self::spec_for_id(id) {
                let reward_arr: Vec<DtoValue> = spec
                    .rewards
                    .iter()
                    .map(|&(pt, tid, qty)| {
                        DtoValue::array([
                            DtoValue::from(pt),
                            DtoValue::from(tid),
                            DtoValue::from(qty),
                        ])
                    })
                    .collect();
                out.push(DtoValue::map([
                    ("id", DtoValue::from(id)),
                    ("num", DtoValue::from(num)),
                    ("reward", DtoValue::Array(reward_arr)),
                ]));
            }
        }
        DtoValue::Array(out)
    }

    /// Seeds/sets recoverable count for a specific `recover_rewards.db` ID (`1..=7`).
    pub fn seed_entry(&mut self, uid: u64, id: u32, num: u32, now_ts: u64) {
        if Self::spec_for_id(id).is_none() || num == 0 {
            return;
        }
        let st = self.players.entry(uid).or_default();
        st.seeded = true;
        st.last_day = now_ts / 86_400;
        st.counts.insert(id, num.min(3));
    }

    fn apply_batch_recovery(
        player: &mut PlayerState,
        recover_type: u32,
        ids: &[u32],
        available_counts: &mut BTreeMap<u32, u32>,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        if recover_type != 1 && recover_type != 2 {
            return Err("invalid_recover_type");
        }
        if ids.is_empty() {
            return Err("no_recover_reward");
        }

        let mut req_counts: BTreeMap<u32, u32> = BTreeMap::new();
        let mut total_cost: u64 = 0;
        let mut pending_rewards: Vec<(u32, u32, u64)> = Vec::new();

        for &id in ids {
            let Some(spec) = Self::spec_for_id(id) else {
                return Err("invalid_recover_id");
            };
            let req = req_counts.entry(id).or_insert(0);
            *req += 1;
            let avail = available_counts.get(&id).copied().unwrap_or(0);
            if *req > avail {
                return Err("no_recover_reward");
            }
            let unit_cost = if recover_type == 1 {
                spec.gold_cost
            } else {
                spec.copper_cost
            };
            total_cost = total_cost.saturating_add(unit_cost);
            for &(pt, tid, qty) in spec.rewards {
                let scaled = Self::scale_qty(qty, recover_type, spec.percentage);
                if scaled > 0 {
                    pending_rewards.push((pt, tid, scaled));
                }
            }
        }

        let cost_pt = if recover_type == 1 { 2 } else { 1 };
        if player.currency_by_price_type(cost_pt) < total_cost {
            return Err(if recover_type == 1 {
                "not_enough_gold"
            } else {
                "not_enough_copper"
            });
        }

        for &(pt, tid, qty) in &pending_rewards {
            if pt == 4 && qty > 0 && player.bag.count_by_tid(tid) == 0 {
                let cat = BagCategory::from_template_id(tid);
                if player.bag.is_category_full(cat) {
                    return Err("bag_full");
                }
            }
        }

        let mut staged_player = player.clone();
        let mut user_fields: BTreeMap<&'static str, DtoValue> = BTreeMap::new();
        if let Some((k, v)) = staged_player.spend_currency_by_price_type(cost_pt, total_cost)? {
            user_fields.insert(k, v);
        }

        let mut bag_deltas: Vec<BagDelta> = Vec::new();
        for (pt, tid, qty) in pending_rewards {
            match pt {
                4 => {
                    bag_deltas.extend(staged_player.bag.add_item(tid, qty as u32, now_ts)?);
                }
                6 => {
                    let copper_amt = qty.saturating_mul(u64::from(staged_player.level.max(1)));
                    if let Some((k, v)) = staged_player.add_currency_by_price_type(1, copper_amt) {
                        user_fields.insert(k, v);
                    }
                }
                other_pt => {
                    if let Some((k, v)) = staged_player.add_currency_by_price_type(other_pt, qty) {
                        user_fields.insert(k, v);
                    }
                }
            }
        }
        *player = staged_player;

        for (id, used) in req_counts {
            if let Some(cur) = available_counts.get_mut(&id) {
                *cur = cur.saturating_sub(used);
                if *cur == 0 {
                    available_counts.remove(&id);
                }
            }
        }

        let mut pushes = Vec::new();
        if let Some(bp) = BagState::build_update_push(&bag_deltas, now_ts) {
            pushes.push(bp);
        }
        if !user_fields.is_empty() {
            pushes.push(PlayerState::build_user_update_push(user_fields, now_ts));
        }

        Ok((DtoValue::from("ok"), pushes))
    }

    /// Claims one missed reward (`recoverReward.recover`, `args = [recoverType, id]`).
    pub fn recover(
        &mut self,
        player: &mut PlayerState,
        recover_type: u32,
        id: u32,
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.ensure_player_state(player, now_ts);
        let st = self.players.entry(player.uid).or_default();
        Self::apply_batch_recovery(player, recover_type, &[id], &mut st.counts, now_ts)
    }

    /// Claims multiple missed rewards (`recoverReward.recoverAll`, `args = [recoverType, idArray]`).
    pub fn recover_all(
        &mut self,
        player: &mut PlayerState,
        recover_type: u32,
        ids: &[u32],
        now_ts: u64,
    ) -> Result<(DtoValue, Vec<PushPacket>), &'static str> {
        self.ensure_player_state(player, now_ts);
        let st = self.players.entry(player.uid).or_default();
        Self::apply_batch_recovery(player, recover_type, ids, &mut st.counts, now_ts)
    }

    pub fn export_player_state(&self, uid: u64) -> Option<DtoValue> {
        let st = self.players.get(&uid)?;
        if !st.seeded && st.last_day == 0 && st.counts.is_empty() {
            return None;
        }
        let mut counts_map = BTreeMap::new();
        for (&id, &num) in &st.counts {
            if num > 0 {
                counts_map.insert(id.to_string(), DtoValue::from(num));
            }
        }
        Some(DtoValue::map([
            ("seeded", DtoValue::from(st.seeded)),
            ("last_day", DtoValue::from(st.last_day)),
            ("counts", DtoValue::Map(counts_map)),
        ]))
    }

    pub fn import_player_state(&mut self, uid: u64, data: &DtoValue) {
        let Some(m) = data.as_map() else {
            return;
        };
        let seeded = m.get("seeded").and_then(DtoValue::as_bool).unwrap_or(false);
        let last_day = m.get("last_day").and_then(DtoValue::as_u64).unwrap_or(0);
        let mut counts = BTreeMap::new();
        if let Some(cm) = m.get("counts").and_then(DtoValue::as_map) {
            for (k, v) in cm {
                if let (Ok(id), Some(num)) = (k.parse::<u32>(), v.as_u32()) {
                    if Self::spec_for_id(id).is_some() && num > 0 {
                        counts.insert(id, num);
                    }
                }
            }
        }
        self.players.insert(
            uid,
            FindBackPlayerState {
                seeded,
                last_day,
                counts,
            },
        );
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    const TS: u64 = 1_795_521_600; // 12:00 UTC

    #[test]
    fn zlib_amf3_roundtrip_and_battle_schema_invariants() {
        let p = PlayerState::new(1001, "ChuaCong", 1);
        let t1 = extract_player_combat_units(&p);
        // Legacy broken 5001 monster ID must auto-remap to >20000 valid monster.db ID!
        let m = CombatUnit::monster(9001, 5001, 0, 5);
        assert!(m.htid > 20_000, "monster htid must be > 20000 in monster.db");
        assert_eq!((m.cur_rage, m.max_rage, m.rage_cost), (50, 100, 100));

        let u1 = build_user_battle_dto(1001, "ChuaCong", 10, 2, 15_000, 0);
        let u2 = build_user_battle_dto(0, "HoangCan", 5, 0, 3_000, 0);
        let sim = simulate_battle(
            700_001,
            false,
            &t1,
            &[m],
            u1,
            u2,
            &[RewardEntry::Copper(1_000)],
        );

        // Phase 1 `serverData` checks
        let seeds = sim
            .server_attack_dto
            .get("arrSeed")
            .and_then(DtoValue::as_array)
            .expect("arrSeed non-empty array");
        assert!(!seeds.is_empty());
        assert!(seeds[0].as_u64().unwrap() > 0);

        let user_info = sim
            .server_attack_dto
            .get("userInfo")
            .and_then(DtoValue::as_map)
            .expect("userInfo MUST be string-keyed Map {'1', '2'}");
        assert!(user_info.contains_key("1") && user_info.contains_key("2"));

        // Phase 2 `fightReport` + Zlib+AMF3 blob roundtrip
        let zblob = sim.to_zlib_amf3_report_bytes();
        assert_eq!(zblob[0], 0x78, "RFC 1950 Zlib header magic");
        let decoded = decode_zlib_amf3(&zblob).expect("decode zlib+AMF3 fightReport");
        assert_eq!(decoded.get("appraisal").and_then(DtoValue::as_u32), Some(50));
        assert_eq!(decoded.get("result").and_then(DtoValue::as_u32), Some(1));
        assert!(decoded
            .get("heroPercentInfo")
            .and_then(DtoValue::as_array)
            .is_some());
        let stats = decoded
            .get("statisticalDataInfo")
            .and_then(DtoValue::as_map)
            .expect("statisticalDataInfo map");
        assert!(stats.get("team1").and_then(|t| t.get("info")).is_some());
        assert!(stats.get("team2").and_then(|t| t.get("info")).is_some());
    }

    #[test]
    fn normal_and_elite_copy_exact_db_unlock_and_sweep_array() {
        let mut p = PlayerState::new(1001, "CopyHero", 106);
        p.level = 30;
        p.execution = 500;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 30;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();

        let mut engine = CopyCampaignEngine::new();
        // Stage 100104 does NOT exist in strongh.db!
        assert_eq!(
            engine.attack_stage(&p, 1001, 100_104, false).unwrap_err(),
            "invalid_copy_stage"
        );

        // Clearing 100101 -> 100102 gives 6 stars (>= 5 box 0, < 10 box 1);
        // clearing through 100105 (4th stage of 1001) MUST NOT prematurely unlock chapter 1002!
        let _ = engine.pass_stage(&mut p, 1001, 100_101, TS).unwrap();
        let _ = engine.pass_stage(&mut p, 1001, 100_102, TS).unwrap();

        // With 6 stars >= 5 (`score_require = [5, 10, 15]`), box 0 succeeds while box 1 (10) rejects
        assert_eq!(
            engine.fetch_chapter_prize(&mut p, 1001, 1, TS).unwrap_err(),
            "stars_not_enough"
        );
        assert!(engine.fetch_chapter_prize(&mut p, 1001, 0, TS).is_ok());

        let _ = engine.pass_stage(&mut p, 1001, 100_103, TS).unwrap();
        let _ = engine.pass_stage(&mut p, 1001, 100_105, TS).unwrap();
        let list_mid = engine.get_list(1001, 1);
        assert!(
            list_mid
                .get("copyData")
                .and_then(|c| c.get("1002"))
                .is_none(),
            "Chapter 1002 must NOT unlock before clearing final boss 100106"
        );

        // Clearing 100106 (Tả Từ) unlocks chapter 1002 AND Elite 2001 (level >= 26)
        let _ = engine.pass_stage(&mut p, 1001, 100_106, TS).unwrap();
        let list_after = engine.get_list(1001, 1);
        assert!(list_after
            .get("copyData")
            .and_then(|c| c.get("1002"))
            .is_some());

        // Sweep returns top-level 1-indexed Array for CopySweepPanel.lua:79
        let (sweep_ret, _) = engine.sweep_stage(&mut p, 1001, 100_101, 3, TS).unwrap();
        assert_eq!(sweep_ret.as_array().expect("top-level sweep array").len(), 3);

        // Elite Copy list (`copy_type = 2`) returns 2001+, never polluted with 1001!
        let elite_list = EliteCopyEngine::get_info(&mut engine, 1001);
        let edata = elite_list
            .get("copyData")
            .and_then(DtoValue::as_map)
            .unwrap();
        assert!(edata.contains_key("2001") && !edata.contains_key("1001"));
    }

    #[test]
    fn daily_copy_babel_dota_rebel_discover_devil_soaring_engines() {
        let mut p = PlayerState::new(1001, "DungeonTester", 201);
        p.level = 60;
        p.gold = 5_000;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 60;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();
        let mut copy_eng = CopyCampaignEngine::new();

        // 1. Daily Copy
        let mut daily = DailyCopyEngine::default();
        let d_info = daily.get_info(1001, Some(1));
        assert!(d_info.get("pass").and_then(DtoValue::as_array).is_some());
        let _ = daily.attack(&p, 1, 1001, &mut copy_eng).unwrap();
        let _ = daily.pass(&mut p, 1, 1001, TS).unwrap();
        let _ = daily.sweep(&mut p, 1, 1001, TS).unwrap();
        let _ = daily.buy_atk_num(&mut p, 1, 1, TS).unwrap();

        // 2. Babel Tower
        let mut babel = BabelTowerEngine::default();
        let b_info = babel.get_babeltower_info(1001, TS);
        assert_eq!(
            b_info
                .get("floorInfo")
                .and_then(|f| f.get("addBuff"))
                .and_then(DtoValue::as_u32),
            Some(1001)
        );
        babel.set_idx(1001, 1, 1).unwrap();
        let (b_atk, _) = babel.attack(&mut p, 1, 1, &mut copy_eng, TS).unwrap();
        assert_eq!(b_atk.get("result").and_then(DtoValue::as_str), Some("success"));
        let next_fl = babel.pass_floor(1001, 1).unwrap();
        assert!(next_fl.get("npcInfo").is_some());
        let (ans, _) = babel.answer(&mut p, 2, 3, 1, TS).unwrap();
        assert_eq!(ans.get("result").and_then(DtoValue::as_str), Some("success"));
        let (auto_rw, _) = babel.auto_receive_reward(&mut p, 1, TS).unwrap();
        assert_eq!(
            auto_rw
                .get("receive")
                .and_then(DtoValue::as_array)
                .unwrap()
                .len(),
            2
        );

        // 3. Dota & Purgatory
        let mut dota = DotaTowerEngine::default();
        assert!(dota.get_info(1001).get("normal_layer").is_some());
        let _ = dota.attack(&p, 1, &mut copy_eng).unwrap();
        let _ = dota.pass(&mut p, 0, 1, true, TS).unwrap();
        let _ = dota.reset(&mut p, TS).unwrap();
        let _ = dota.sweep(&mut p, 0, TS).unwrap();

        // 4. Rebel (`BaseShopProxy` dependency!) + Boss + Fiend
        let mut boss_rebel = WorldBossAndRebelEngine::new();
        let r_info = boss_rebel.get_rebel_info(&p, TS);
        assert_eq!(r_info.get("level_record").and_then(DtoValue::as_u32), Some(60));
        assert!(r_info
            .get("damage_reward")
            .and_then(DtoValue::as_array)
            .is_some());
        assert!(r_info
            .get("self_rebel")
            .and_then(|sr| sr.get("va_reward"))
            .is_some());
        let _ = boss_rebel.attack_rebel(&mut p, 1, 1, &mut copy_eng, TS).unwrap();
        assert!(boss_rebel.get_boss_data(&p, TS).get("atker").is_some());
        let boss_fiend = boss_rebel.get_boss_fiend_info(&p, TS);
        assert!(boss_fiend.get("boss").and_then(|b| b.get("va_kill_uid")).is_some());
        assert!(boss_fiend.get("atker").and_then(|a| a.get("va_open_envelope")).is_some());
        let (boss_atk, _) = boss_rebel.attack_boss(&mut p, &mut copy_eng, TS).unwrap();
        assert_eq!(boss_atk.get("ret").and_then(DtoValue::as_u32), Some(1));
        assert!(boss_atk.get("atk_hp").and_then(DtoValue::as_u64).unwrap_or(0) > 0);
        assert!(boss_atk.get("br").is_some());
        let fiend_info = boss_rebel.get_fiend_info(TS);
        assert!(fiend_info.get("fiend").and_then(|f| f.get("max_hp")).is_some());
        assert!(fiend_info.get("atker").and_then(|a| a.get("total_atk_hp")).is_some());

        // 5. AwakeCopy, Discover, DevilCopy, SoaringCopy
        let mut awake = AwakeCopyEngine::default();
        assert!(awake.get_info(1001).get("pass_str").is_some());
        let _ = awake.quick_battle(&mut p, 1, &mut copy_eng, TS).unwrap();

        let mut disc = DiscoverEngine::default();
        let disc_info = disc.get_discover(1001, 1);
        assert!(disc_info.get("cur_hp").is_some());
        assert_eq!(disc_info.get("monster_id").and_then(DtoValue::as_u32), Some(1));
        let disc_atk = disc.attack(&p, 1, &mut copy_eng).unwrap();
        assert!(disc_atk.get("damage").and_then(DtoValue::as_u64).unwrap_or(0) > 0);
        disc.patrol(1001, 1, TS).unwrap();
        let _ = disc.receive_patrol_reward(&mut p, 1, TS + 60).unwrap();

        let mut devil = DevilCopyEngine::default();
        assert!(devil.get_info(1001).get("va_copy").is_some());
        let _ = devil.pass(&mut p, 1, &mut copy_eng, TS).unwrap();

        let mut soaring = SoaringCopyEngine::default();
        assert!(soaring.get_info(1001).get("va_copy").is_some());
        let _ = soaring.pass(&mut p, 1, &mut copy_eng, TS).unwrap();
    }

    #[test]
    fn arena_signin_online_dailytask_achievement_and_eatchicken() {
        let mut p = PlayerState::new(1001, "ActivityTester", 201);
        p.level = 50;
        p.vip = 4;
        p.gold = 5_000;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 50;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();
        let mut copy_eng = CopyCampaignEngine::new();

        // Arena: reward_time, challenge draw/flop + top10/opponents, sweep res, buy_atk_num sync, TM Arena
        let mut arena = ArenaEngine::new();
        let enter = arena.enter_arena(&p);
        assert!(enter
            .get("res")
            .and_then(|r| r.get("reward_time"))
            .and_then(DtoValue::as_u64)
            .is_some());
        for comp in enter
            .get("res")
            .and_then(|r| r.get("top10"))
            .and_then(DtoValue::as_array)
            .unwrap()
        {
            let utid = comp.get("utid").and_then(DtoValue::as_u32).unwrap_or(0);
            assert!((1..=2).contains(&utid), "NPC arena utid must be 1 or 2, got {utid}");
        }
        let (ch_ret, _, _) = arena.challenge(&mut p, 15, &mut copy_eng, TS).unwrap();
        assert!(ch_ret.get("draw").is_some());
        assert!(ch_ret.get("top10").and_then(DtoValue::as_array).is_some());
        let (sw_ret, _) = arena.sweep(&mut p, 14, 3, TS).unwrap();
        assert_eq!(
            sw_ret
                .get("res")
                .and_then(|r| r.get("result"))
                .and_then(DtoValue::as_u32),
            Some(1)
        );
        let _ = arena.buy_atk_num(&mut p, 2, TS).unwrap();
        assert_eq!(
            arena
                .enter_arena(&p)
                .get("buy_num")
                .and_then(DtoValue::as_u32),
            Some(2)
        );
        assert_eq!(
            arena.tm_get_info(&p).get("err").and_then(DtoValue::as_str),
            Some("ok")
        );

        // Sign-In & SuperCheckin & Online
        let mut sign = SignAndOnlineService::default();
        let s0 = sign.get_sign_info(1001, TS);
        assert_eq!(s0.get("level_sign").and_then(DtoValue::as_u32), Some(0));
        assert_eq!(
            s0.get("last_sign_vip_multi").and_then(DtoValue::as_u32),
            Some(0)
        );
        let (s_today, _) = sign.sign_today(&mut p, TS).unwrap();
        assert_eq!(s_today.get("vip_multi").and_then(DtoValue::as_bool), Some(false));
        assert_eq!(
            sign.get_sign_info(1001, TS)
                .get("last_sign_time")
                .and_then(DtoValue::as_u64),
            Some(TS)
        );
        assert!(sign
            .get_super_checkin_info(1001, TS)
            .get("va_sign")
            .is_some());
        let onl = sign.get_online_info(&p);
        assert!(onl.get("va_fetched").and_then(DtoValue::as_array).is_some());

        // DailyTask, Achievement & EatChicken
        let mut dt = DailyTaskEngine::default();
        assert!(dt.get_info(&p).get("dailytask").is_some());
        let _ = dt.receive_task(&mut p, 1, TS).unwrap();
        let _ = dt.receive_active_point(&mut p, 20, TS).unwrap();

        let mut ach = AchievementEngine::default();
        assert!(ach.get_show_achievements(1001).get("achievements").is_some());
        let _ = ach.receive_achievement_prize(&mut p, 1, TS).unwrap();

        let mut chicken = EatChickenService::default();
        assert_eq!(chicken.get_info(1001, TS), DtoValue::Bool(true));
        let exec_before = p.execution;
        let (eat_ret, _) = chicken.eat_chicken(&mut p, TS).unwrap();
        assert_eq!(eat_ret.get("power").and_then(DtoValue::as_u32), Some(50));
        assert_eq!(p.execution, exec_before + 50);
        assert_eq!(chicken.get_info(1001, TS), DtoValue::Bool(false));
    }

    #[test]
    fn m3_engines_export_import_roundtrip_and_online_tier_persistence() {
        let mut p = PlayerState::new(1001, "PersistHero", 1);
        p.level = 50;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 50;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();
        p.online_accum_secs = 1_200;

        let mut arena = ArenaEngine::new();
        let mut cp = CopyCampaignEngine::new();
        let _ = arena.challenge(&mut p, 15, &mut cp, TS).unwrap();
        let _ = arena.fetch_challenge_num_reward(&mut p, 1, TS).unwrap();
        let arena_snap = arena.export_player_state(1001).expect("arena snapshot");
        let mut arena2 = ArenaEngine::new();
        arena2.import_player_state(1001, &arena_snap);
        assert_eq!(
            arena2.enter_arena(&p).get("position").and_then(DtoValue::as_u32),
            Some(15)
        );
        assert_eq!(
            arena2.fetch_challenge_num_reward(&mut p, 1, TS),
            Err("already_claimed")
        );

        let mut sign = SignAndOnlineService::default();
        let _ = sign.sign_today(&mut p, TS).unwrap();
        let _ = sign.fetch_online_reward(&mut p, 1, TS).unwrap();
        let sign_snap = sign.export_player_state(1001).expect("sign snapshot");
        let mut sign2 = SignAndOnlineService::default();
        sign2.import_player_state(1001, &sign_snap);
        assert_eq!(
            sign2.fetch_online_reward(&mut p, 1, TS),
            Err("online_tier_already_claimed")
        );
        assert_eq!(
            sign2.get_online_info(&p).get("va_fetched").and_then(DtoValue::as_array).map(|a| a.len()),
            Some(1)
        );

        let mut dt = DailyTaskEngine::default();
        let _ = dt.receive_task(&mut p, 1, TS).unwrap();
        let dt_snap = dt.export_player_state(1001).expect("dt snapshot");
        let mut dt2 = DailyTaskEngine::default();
        dt2.import_player_state(1001, &dt_snap);
        assert_eq!(dt2.receive_task(&mut p, 1, TS), Err("task_already_claimed"));

        let mut ach = AchievementEngine::default();
        let _ = ach.receive_achievement_prize(&mut p, 1, TS).unwrap();
        let ach_snap = ach.export_player_state(1001).expect("ach snapshot");
        let mut ach2 = AchievementEngine::default();
        ach2.import_player_state(1001, &ach_snap);
        assert_eq!(
            ach2.receive_achievement_prize(&mut p, 1, TS),
            Err("achievement_already_claimed")
        );

        let mut chicken = EatChickenService::default();
        let _ = chicken.eat_chicken(&mut p, TS).unwrap();
        let chk_snap = chicken.export_player_state(1001).expect("chicken snapshot");
        let mut chicken2 = EatChickenService::default();
        chicken2.import_player_state(1001, &chk_snap);
        assert_eq!(chicken2.get_info(1001, TS), DtoValue::Bool(false));
    }

    #[test]
    fn rebel_timer_normalization_babel_ids_dota_cap_and_find_back() {
        let mut p = PlayerState::new(2002, "HardenedHero", 1);
        p.level = 50;
        p.gold = 5_000;
        p.copper = 1_000_000;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 50;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();
        let mut cp = CopyCampaignEngine::new();

        // 1. Rebel timer normalization (`0 <= now_ts - last_recovery_time < 3600`)
        assert_eq!(RebelPlayerState::default().last_recovery_time, 0);
        let mut rebel = WorldBossAndRebelEngine::new();
        let now1 = 1_800_000_000u64;
        let info1 = rebel.get_rebel_info(&p, now1);
        assert_eq!(
            info1.get("last_recovery_time").and_then(DtoValue::as_u64),
            Some(now1)
        );
        // Attack twice -> atk_count drops from 10 to 8, last_recovery_time = now1
        let _ = rebel.attack_rebel(&mut p, 1, 2, &mut cp, now1).unwrap();
        // Advance 2.5 hours (9000s) -> +2 ticks recovered (atk_count = 10), last_recovery_time = now1 + 7200
        let now2 = now1 + 9_000;
        let info2 = rebel.get_rebel_info(&p, now2);
        assert_eq!(info2.get("atk_count").and_then(DtoValue::as_u32), Some(10));
        let lrt2 = info2
            .get("last_recovery_time")
            .and_then(DtoValue::as_u64)
            .unwrap();
        assert!(now2 >= lrt2 && now2 - lrt2 < REBEL_RECOVER_SECS);
        // Advance another 10 hours past Lv50 max (12) -> caps at 12 and sets last_recovery_time = now3
        let now3 = now2 + 36_000;
        let info3 = rebel.get_rebel_info(&p, now3);
        assert_eq!(info3.get("atk_count").and_then(DtoValue::as_u32), Some(12));
        assert_eq!(
            info3.get("last_recovery_time").and_then(DtoValue::as_u64),
            Some(now3)
        );

        // 2. BabelTower valid NPC IDs (`1, 2, 38, 46, 74` in `1..=371`, never `1011/1013/1021`)
        let mut babel = BabelTowerEngine::default();
        let b_info = babel.get_babeltower_info(p.uid, now1);
        let npc_info = b_info
            .get("floorInfo")
            .and_then(|f| f.get("npcInfo"))
            .and_then(DtoValue::as_map)
            .expect("npcInfo map");
        let npcs: Vec<u32> = npc_info
            .values()
            .filter_map(|v| v.get("npc").and_then(DtoValue::as_u32))
            .collect();
        assert_eq!(npcs, vec![1, 2, 38, 46, 74]);

        // 3. DotaTower normal cap 270 vs TimeMachine cap 310
        let mut dota = DotaTowerEngine::default();
        assert!(dota.attack_ext(&p, 270, false, &mut cp).is_ok());
        assert_eq!(
            dota.attack_ext(&p, 271, false, &mut cp).unwrap_err(),
            "invalid_tower_layer"
        );
        assert!(dota.attack_ext(&p, 271, true, &mut cp).is_ok());
        assert!(dota.attack_ext(&p, 310, true, &mut cp).is_ok());
        assert_eq!(
            dota.attack_ext(&p, 311, true, &mut cp).unwrap_err(),
            "invalid_tower_layer"
        );

        // 4. FindBackEngine (`recoverReward.*`): Lv29 empty -> Lv30+ seeded, gold/copper recovery & persistence
        let mut fb = FindBackEngine::default();
        p.level = 29;
        assert_eq!(fb.get_info(&p, now1).as_array().unwrap().len(), 0);
        p.level = 50;
        let fb_info = fb.get_info(&p, now1);
        assert_eq!(fb_info.as_array().unwrap().len(), 3);

        // Gold recover id=1 (cost 20 gold -> +700 arena_coin, +70 item 15005)
        let gold_before = p.gold;
        let arena_before = p.arena_coin;
        let (rec1, pushes1) = fb.recover(&mut p, 1, 1, now1).unwrap();
        assert_eq!(rec1.as_str(), Some("ok"));
        assert_eq!(p.gold, gold_before - 20);
        assert_eq!(p.arena_coin, arena_before + 700);
        assert_eq!(p.bag.count_by_tid(15005), 70);
        assert!(pushes1.iter().any(|pk| pk.callback_name == push::BAG_UPDATE));
        assert!(pushes1.iter().any(|pk| pk.callback_name == push::USER_UPDATE));

        // Copper recoverAll [4, 5] (cost 200k copper, 80% rewards incl. COPPER_LEVEL 6 = 800 * 50)
        let copper_before = p.copper;
        let exec_before = p.execution;
        let (rec_all, _) = fb.recover_all(&mut p, 2, &[4, 5], now1).unwrap();
        assert_eq!(rec_all.as_str(), Some("ok"));
        // id=4: 60*0.8 = 48 exec; id=5: 800 arena_coin, 800*50=40_000 copper, 32 item 15005; cost 200_000
        assert_eq!(p.execution, exec_before + 48);
        assert_eq!(p.copper, copper_before - 200_000 + 40_000);
        assert_eq!(p.bag.count_by_tid(15005), 70 + 32);
        assert_eq!(fb.get_info(&p, now1).as_array().unwrap().len(), 0);

        // Export/Import + next-day rollover adds +1 missed day
        let snap = fb.export_player_state(p.uid).expect("fb snapshot");
        let mut fb2 = FindBackEngine::default();
        fb2.import_player_state(p.uid, &snap);
        assert_eq!(fb2.get_info(&p, now1).as_array().unwrap().len(), 0);
        let next_day = fb2.get_info(&p, now1 + 86_400);
        assert_eq!(next_day.as_array().unwrap().len(), 3);
    }

    #[test]
    fn test_copy_sweep_honors_strongh_daily_limit_99_for_100101() {
        let mut p = PlayerState::new(9011, "SweepLimit", 1);
        p.level = 50;
        p.vip = 5;
        p.execution = 5_000;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 50;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();

        let mut engine = CopyCampaignEngine::new();
        let now = 1_700_000_000u64;
        // First clear stage 100101 once (`pass = 1`), then 98 sweeps bring pass == 99, 100th fails.
        let (pass_ret, _) = engine
            .pass_stage(&mut p, 1001, 100_101, now)
            .expect("initial clear");
        assert_eq!(
            pass_ret.get("battle_result").and_then(DtoValue::as_u32),
            Some(1)
        );

        let (sw_98, _) = engine
            .sweep_stage_ext(&mut p, 1001, 100_101, 98, now + 1, false)
            .expect("98 sweeps up to 99");
        assert!(
            sw_98.as_array().map(|a| a.len() == 98).unwrap_or(false),
            "98 sweeps should return 98 sweep entries"
        );
        let err = engine
            .sweep_stage_ext(&mut p, 1001, 100_101, 1, now + 2, false)
            .expect_err("100th daily attempt should be rejected");
        assert_eq!(err, "attack_limit_reached");
    }

    #[test]
    fn test_build_other_formation_dto_uses_one_based_slots_and_omits_zero() {
        let mut target = PlayerState::new(9012, "OtherFormation", 1);
        target.level = 42;
        target.roster.formation = [10_000_001, 0, 0, 0, 0, 0];

        let mut all_players = BTreeMap::new();
        all_players.insert(target.uid, target.clone());

        let arena = ArenaEngine::new();
        let dto = arena.build_other_formation_dto("9012", &target, &all_players);
        let pos = dto
            .get("position")
            .and_then(DtoValue::as_map)
            .expect("position map");
        assert_eq!(pos.get("1").and_then(DtoValue::as_u64), Some(10_000_001));
        assert!(pos.get("0").is_none());
        for k in ["2", "3", "4", "5", "6"] {
            assert!(pos.get(k).is_none(), "slot {k} must be omitted when 0");
        }
        assert!(dto.get("soulStone").is_some());
        assert!(dto.get("soulJade").is_some());
        assert!(dto.get("topanimal").is_some());

        let bot_dto = arena.build_other_formation_dto("999999", &target, &all_players);
        let bot_pos = bot_dto
            .get("position")
            .and_then(DtoValue::as_map)
            .expect("bot position map");
        assert_eq!(bot_pos.len(), 1);
        assert!(bot_pos.get("1").and_then(DtoValue::as_u64).unwrap_or(0) > 0);
        assert!(bot_pos.get("2").is_none());
    }

    #[test]
    fn test_super_map_engine_march_battle_and_wal_roundtrip() {
        let mut p = PlayerState::new(9014, "SuperMapHero", 1);
        p.guild_id = 77_001;
        p.level = 65;
        p.vip = 4;
        p.gold = 5_000;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 65;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();

        let mut all_players = BTreeMap::new();
        all_players.insert(p.uid, p.clone());

        let mut copy_eng = CopyCampaignEngine::new();
        let mut sm = SuperMapEngine::default();
        let now = 1_700_000_000u64;
        let enter = sm.user_enter(&p, &all_players, now);
        assert_eq!(enter.0.get("err").and_then(DtoValue::as_u32), Some(0));
        assert!(!enter.1.is_empty());

        let march_ret = sm.march(p.uid, 100_601, now + 1);
        assert_eq!(
            march_ret.0.get("TargetBuildId").and_then(DtoValue::as_u32),
            Some(100_601)
        );

        let battle = sm.challenge(&mut p, 9014, &mut copy_eng, now + 2);
        assert_eq!(battle.0.get("err").and_then(DtoValue::as_u32), Some(0));

        let snap = sm.export_player_state(p.uid).expect("sm snapshot");
        let mut sm2 = SuperMapEngine::default();
        sm2.import_player_state(p.uid, &snap);
        all_players.insert(p.uid, p.clone());
        let logs = sm2.get_guild_battle_log(&p, &all_players);
        assert!(
            logs.get("ret")
                .and_then(|r| r.get("UserBattleLogList"))
                .and_then(DtoValue::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false),
            "UserBattleLogList must persist across WAL snapshot: {logs:?}"
        );
    }

    #[test]
    fn test_hero_book_32_htid_filter_and_wal() {
        let mut p = PlayerState::new(9020, "BookHero", 1);
        p.roster.recruit_hero(101, 10, TS);
        p.roster.recruit_hero(1101, 10, TS); // evolved variant not in 32-htid book

        let mut hb = HeroBookEngine::new();
        assert_eq!(hb.activate(p.uid, 1), Err("invalid_htid"));
        assert_eq!(hb.activate(p.uid, 2), Err("invalid_htid"));
        assert_eq!(hb.activate(p.uid, 1101), Err("invalid_htid"));

        let info0 = hb.get_info(&p);
        let map0 = info0.as_map().expect("heroBook map");
        assert!(map0.get("1").is_none(), "protagonist 1 must be excluded");
        assert!(map0.get("1101").is_none(), "non-book htid must be excluded");
        assert_eq!(map0.get("101").and_then(DtoValue::as_u32), Some(1));

        assert_eq!(hb.activate(p.uid, 101), Ok(DtoValue::from("ok")));
        let info1 = hb.get_info(&p);
        assert_eq!(
            info1.as_map().and_then(|m| m.get("101")).and_then(DtoValue::as_u32),
            Some(2)
        );

        let snap = hb.export_player_state(p.uid).expect("heroBook snap");
        let mut hb2 = HeroBookEngine::new();
        hb2.import_player_state(p.uid, &snap);
        assert_eq!(
            hb2.get_info(&p).as_map().and_then(|m| m.get("101")).and_then(DtoValue::as_u32),
            Some(2)
        );
    }

    #[test]
    fn test_copy_campaign_main_vs_tm_isolation_and_wal_roundtrip() {
        let mut p = PlayerState::new(9021, "IsoHero", 1);
        p.execution = 2_000;
        p.level = 80;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 80;
        p.roster.heroes.get_mut(&10_000_001).unwrap().recalculate_stats();

        let mut copy = CopyCampaignEngine::new();
        assert!(copy.attack_stage(&p, 1001, 100101, false).is_ok());
        assert!(copy.pass_stage(&mut p, 1001, 100101, TS).is_ok());
        assert!(copy.sweep_stage_ext(&mut p, 1001, 100101, 98, TS, false).is_ok());
        assert_eq!(
            copy.sweep_stage_ext(&mut p, 1001, 100101, 1, TS, false).unwrap_err(),
            "attack_limit_reached"
        );

        // TM copy must remain completely clean (`0` stars, `0` attacks, `99` remaining)
        assert_eq!(copy.player_copy_star_summary(p.uid, false).0, 3);
        assert_eq!(copy.player_copy_star_summary(p.uid, true), (0, 0, 0));
        assert_eq!(copy.max_tm_copy_stage_id(p.uid), 0);
        let tm_chap = copy.get_chapter_ext(p.uid, 1001, true);
        assert_eq!(tm_chap.get("score").and_then(DtoValue::as_u32), Some(0));

        // Now clear a TM stage independently
        assert!(copy.attack_tm_stage(&p, 1001, 100101).is_ok());
        assert!(copy.pass_tm_stage(&mut p, 1001, 100101, TS).is_ok());
        assert_eq!(copy.player_copy_star_summary(p.uid, true).0, 3);
        assert_eq!(copy.max_tm_copy_stage_id(p.uid), 100101);

        // Export & import WAL preserves both Main `"1"` and TM `"tm"."1"` without cross-bleed
        let exported = copy.export_player_progress(p.uid);
        assert!(exported.get("1").is_some());
        assert!(exported.get("tm").and_then(|t| t.get("1")).is_some());

        let mut copy2 = CopyCampaignEngine::new();
        copy2.import_player_progress(p.uid, &exported);
        assert_eq!(copy2.player_copy_star_summary(p.uid, false).0, 3);
        assert_eq!(copy2.player_copy_star_summary(p.uid, true).0, 3);
        assert_eq!(copy2.max_tm_copy_stage_id(p.uid), 100101);
        let main_rec = copy2
            .get_chapter_ext(p.uid, 1001, false)
            .get("va_copy_info")
            .and_then(|v| v.get("100101"))
            .and_then(|s| s.get("pass"))
            .and_then(DtoValue::as_u32);
        let tm_rec = copy2
            .get_chapter_ext(p.uid, 1001, true)
            .get("va_copy_info")
            .and_then(|v| v.get("100101"))
            .and_then(|s| s.get("pass"))
            .and_then(DtoValue::as_u32);
        assert_eq!(main_rec, Some(99));
        assert_eq!(tm_rec, Some(1));
    }

    #[test]
    fn test_cross_guild_lifecycle_and_wal_roundtrip() {
        use crate::cross_guild::CrossGuildEngine;
        let mut p1 = PlayerState::new(9030, "GuildBoss", 1);
        p1.copper = 600_000_000;
        let p2 = PlayerState::new(9031, "Applicant", 2);

        let mut all_players = BTreeMap::new();
        all_players.insert(p1.uid, p1.clone());
        all_players.insert(p2.uid, p2.clone());

        let mut cg = CrossGuildEngine::new();
        // Seeded NPC guild 10_001 is present
        let list0 = cg.get_guild_list(p2.uid, 0, 10, None, &all_players);
        assert_eq!(list0.get("count").and_then(DtoValue::as_u32), Some(1));
        assert_eq!(cg.apply_guild(&p2, 10_001, TS), DtoValue::from("ok"));
        assert_eq!(cg.cancel_apply(p2.uid, 10_001), DtoValue::from("ok"));

        // Create player guild
        let (cr, _) = cg.create_guild(&mut p1, "LongHổ", TS).expect("create");
        assert_eq!(cr.get("ret").and_then(DtoValue::as_str), Some("ok"));
        assert_eq!(p1.copper, 100_000_000);
        let gid = p1.cross_guild_id;
        assert!(gid > 10_001);

        all_players.insert(p1.uid, p1.clone());
        assert_eq!(cg.apply_guild(&p2, gid, TS), DtoValue::from("ok"));
        let apply_list = cg.get_guild_apply_list(p1.uid, 0, 10);
        assert_eq!(apply_list.get("count").and_then(DtoValue::as_u32), Some(1));
        let (agree_res, _) = cg.agree_apply(p1.uid, 1, &mut all_players, TS + 1);
        assert_eq!(agree_res, DtoValue::from("ok"));

        let (sign_res, _) = cg.sign(&mut p1, TS + 2).expect("sign");
        assert_eq!(sign_res, DtoValue::from("ok"));
        assert_eq!(cg.sign(&mut p1, TS + 2).expect("signed").0, DtoValue::from("signed"));
        assert_eq!(cg.modify_post(p1.uid, "Notice!"), DtoValue::from("ok"));
        assert_eq!(cg.modify_slogan(p1.uid, "Slogan!"), DtoValue::from("ok"));
        assert_eq!(cg.modify_qq(p1.uid, "123456"), DtoValue::from("ok"));
        assert_eq!(cg.modify_icon(p1.uid, 2), DtoValue::from("ok"));

        let snap1 = cg.export_player_state(p1.uid).expect("p1 cg snap");
        let snap2 = cg.export_player_state(p2.uid).expect("p2 cg snap");
        let mut cg2 = CrossGuildEngine::new();
        cg2.import_player_state(p1.uid, &snap1);
        cg2.import_player_state(p2.uid, &snap2);
        let ginfo = cg2.get_guild_info(p1.uid, &all_players, TS + 2);
        assert_eq!(ginfo.get("guild_name").and_then(DtoValue::as_str), Some("LongHổ"));
        assert_eq!(ginfo.get("member_num").and_then(DtoValue::as_u32), Some(2));
        assert_eq!(ginfo.get("qq").and_then(DtoValue::as_str), Some("123456"));

        let mut p2_mut = all_players.get(&p2.uid).cloned().unwrap();
        assert_eq!(cg2.quit_guild(&mut p2_mut, &mut all_players, TS + 3), DtoValue::from("ok"));
        assert_eq!(cg2.dismiss(p1.uid, &mut all_players, TS + 4), DtoValue::from("ok"));
        assert_eq!(
            cg2.get_guild_info(p1.uid, &all_players, TS + 4),
            DtoValue::from("not_In_Guild")
        );
    }

    #[test]
    fn test_build_other_formation_dto_uses_property_key_names() {
        let p = PlayerState::new(9101, "FormCheck", 1);
        let mut all_players = BTreeMap::new();
        all_players.insert(p.uid, p.clone());
        let arena = ArenaEngine::new();
        let dto = arena.build_other_formation_dto(&p.uid.to_string(), &p, &all_players);
        let all_heros = dto.get("allHeros").and_then(DtoValue::as_map).unwrap();
        assert!(!all_heros.is_empty());
        for hero_val in all_heros.values() {
            let attr = hero_val.get("heroAttr").and_then(DtoValue::as_map).unwrap();
            assert!(attr.get("hpBase").and_then(DtoValue::as_u64).is_some());
            assert!(attr.get("meleeDefBase").and_then(DtoValue::as_u64).is_some());
            assert!(attr.get("magicDefBase").and_then(DtoValue::as_u64).is_some());
            assert!(attr.get("generalAtkBase").and_then(DtoValue::as_u64).is_some());
            for legacy in ["1", "4", "5", "9"] {
                assert!(attr.get(legacy).is_none(), "legacy key {legacy} must not exist");
            }
        }
    }

    #[test]
    fn test_cross_guild_world_state_and_stale_member_seq_guard() {
        use crate::cross_guild::CrossGuildEngine;
        let mut p1 = PlayerState::new(9201, "Leader", 1);
        p1.copper = 600_000_000;
        p1.server_id = "game2900162".into();
        let p2 = PlayerState::new(9202, "Member", 2);
        let p3 = PlayerState::new(9203, "Applicant", 1);

        let mut all_players = BTreeMap::new();
        all_players.insert(p1.uid, p1.clone());
        all_players.insert(p2.uid, p2.clone());
        all_players.insert(p3.uid, p3.clone());

        let mut cg = CrossGuildEngine::new();
        cg.create_guild(&mut p1, "InitG", TS).unwrap();
        let gid = p1.cross_guild_id;
        assert_eq!(cg.apply_guild(&p2, gid, TS), DtoValue::from("ok"));
        assert_eq!(cg.agree_apply(p1.uid, 1, &mut all_players, TS + 1).0, DtoValue::from("ok"));

        // Capture stale snapshot for p2 BEFORE p1 modifies guild metadata
        let stale_p2 = cg.export_player_state(p2.uid).unwrap();

        assert_eq!(cg.modify_post(p1.uid, "UpdatedPost"), DtoValue::from("ok"));
        assert_eq!(cg.modify_slogan(p1.uid, "UpdatedSlog"), DtoValue::from("ok"));
        assert_eq!(cg.modify_icon(p1.uid, 5), DtoValue::from("ok"));
        assert_eq!(cg.modify_name(&mut p1, "NewG", "000000", TS + 2).0, DtoValue::from("ok"));
        assert_eq!(
            cg.tech_level_up(p1.uid, 1).get("level").and_then(DtoValue::as_u32),
            Some(1)
        );
        assert_eq!(cg.apply_guild(&p3, gid, TS + 3), DtoValue::from("ok"));

        // Per-player import with stale p2 imported AFTER fresh p1 must NOT clobber NewG
        let fresh_p1 = cg.export_player_state(p1.uid).unwrap();
        let mut cg_seq = CrossGuildEngine::new();
        cg_seq.import_player_state(p1.uid, &fresh_p1);
        cg_seq.import_player_state(p2.uid, &stale_p2);
        let info_seq = cg_seq.get_guild_info(p2.uid, &all_players, TS + 4);
        assert_eq!(info_seq.get("guild_name").and_then(DtoValue::as_str), Some("NewG"));
        assert_eq!(info_seq.get("post").and_then(DtoValue::as_str), Some("UpdatedPost"));
        assert_eq!(info_seq.get("guild_icon").and_then(DtoValue::as_u32), Some(5));
        assert_eq!(cg_seq.get_tech_info(p1.uid).get("1").and_then(|v| v.get("level")).and_then(DtoValue::as_u32), Some(1));

        // World-state roundtrip preserves dynamics, tech_levels, and pending applies
        let world_snap = cg.export_world_state();
        let mut cg_world = CrossGuildEngine::new();
        cg_world.import_world_state(&world_snap);
        assert_eq!(cg_world.get_guild_apply_list(p1.uid, 0, 10).get("count").and_then(DtoValue::as_u32), Some(1));
        let dyns = cg_world.get_dynamic_list(p1.uid);
        assert!(dyns.as_array().is_some_and(|a| !a.is_empty()));
        assert_eq!(
            cg_world.get_tech_info(p1.uid).get("1").and_then(|v| v.get("level")).and_then(DtoValue::as_u32),
            Some(1)
        );
        assert_eq!(cg_world.dismiss(p1.uid, &mut all_players, TS + 5), DtoValue::from("ok"));
        let world_after_dismiss = cg_world.export_world_state();
        let mut cg_after_dismiss = CrossGuildEngine::new();
        cg_after_dismiss.import_world_state(&world_after_dismiss);
        assert_eq!(
            cg_after_dismiss.get_guild_info(p2.uid, &all_players, TS + 6),
            DtoValue::from("not_In_Guild")
        );
    }

    #[test]
    fn test_copy_progression_gates_reject_locked_stages_and_chapters() {
        let mut p = PlayerState::new(9201, "GateHero", 1);
        p.execution = 500;
        p.level = 50;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 50;
        p.roster.heroes.get_mut(&10_000_001).unwrap().recalculate_stats();

        let mut copy = CopyCampaignEngine::new();
        assert_eq!(
            copy.attack_stage(&p, 1001, 100102, false).unwrap_err(),
            "stage_locked"
        );
        assert_eq!(
            copy.pass_stage(&mut p, 1001, 100102, TS).unwrap_err(),
            "stage_locked"
        );
        assert_eq!(
            copy.attack_stage(&p, 1002, 100201, false).unwrap_err(),
            "chapter_locked"
        );
        assert_eq!(
            copy.pass_stage(&mut p, 1002, 100201, TS).unwrap_err(),
            "chapter_locked"
        );
        // Inspecting chapter 1002 via get_chapter must NOT unlock 1002
        let _ = copy.get_chapter(p.uid, 1002);
        assert_eq!(
            copy.attack_stage(&p, 1002, 100201, false).unwrap_err(),
            "chapter_locked"
        );

        // Sequential clear through 100106 unlocks 100201
        for st in [100101, 100102, 100103, 100105, 100106] {
            assert!(copy.attack_stage(&p, 1001, st, false).is_ok());
            assert!(copy.pass_stage(&mut p, 1001, st, TS).is_ok());
        }
        assert!(copy.attack_stage(&p, 1002, 100201, false).is_ok());
        assert!(copy.pass_stage(&mut p, 1002, 100201, TS).is_ok());
    }

    #[test]
    fn test_copy_sweep_triggers_level_up_matching_copy_pass() {
        let curve = gserver_data::exp_curve_by_id(1).expect("protagonist exp curve 1");
        let base_exp_11 = curve.total_exp_for_level(11);

        let mut p = PlayerState::new(9202, "SweepHero", 1);
        p.level = 11;
        p.exp = base_exp_11;
        p.execution = 300;
        let main_hid = p.roster.formation[0];
        {
            let mh = p.roster.heroes.get_mut(&main_hid).unwrap();
            mh.level = 11;
            mh.exp = base_exp_11;
            mh.recalculate_stats();
        }
        let ff_before = p.fight_force();

        let mut copy = CopyCampaignEngine::new();
        assert!(copy.attack_stage(&p, 1001, 100101, false).is_ok());
        assert!(copy.pass_stage(&mut p, 1001, 100101, TS).is_ok());
        // After 1 pass at lv=11, cumulative exp increases by 660.
        let exp_after_one = base_exp_11 + 660;
        let lv_after_one = curve.level_from_total_exp(exp_after_one, 11).min(200);
        assert_eq!(p.level, lv_after_one);
        assert_eq!(p.exp, exp_after_one);
        assert_eq!(p.roster.heroes[&main_hid].exp, exp_after_one);

        // Build an identical shadow player and run 10 manual copy.pass calls to assert exact parity.
        let mut p_pass = p.clone();
        let mut copy_pass = CopyCampaignEngine::new();
        assert!(copy_pass.attack_stage(&p_pass, 1001, 100101, false).is_ok());
        assert!(copy_pass.pass_stage(&mut p_pass, 1001, 100101, TS).is_ok());
        p_pass.level = p.level;
        p_pass.exp = p.exp;
        p_pass.execution = p.execution;
        {
            let mh = p_pass.roster.heroes.get_mut(&main_hid).unwrap();
            mh.level = p.roster.heroes[&main_hid].level;
            mh.exp = p.roster.heroes[&main_hid].exp;
            mh.recalculate_stats();
        }
        for i in 0..10 {
            assert!(copy_pass.attack_stage(&p_pass, 1001, 100101, false).is_ok());
            assert!(copy_pass.pass_stage(&mut p_pass, 1001, 100101, TS + 1 + i).is_ok());
        }

        // 10 sweeps should advance level & cumulative EXP matching 10 pass_stage calls.
        let (sweep_ret, pushes) = copy.sweep_stage_ext(&mut p, 1001, 100101, 10, TS + 1, false).unwrap();
        assert_eq!(sweep_ret.as_array().unwrap().len(), 10);
        let expected_exp = p_pass.exp;
        let expected_lv = curve.level_from_total_exp(expected_exp, lv_after_one).min(200);
        assert!(p.level > 11, "sweep must advance level past 11, got {}", p.level);
        assert_eq!(p.level, expected_lv);
        assert_eq!(p.exp, expected_exp);
        assert_eq!(p.level, p_pass.level);
        assert_eq!(p.exp, p_pass.exp);
        assert_eq!(p.roster.heroes[&main_hid].level, expected_lv);
        assert_eq!(p.roster.heroes[&main_hid].exp, expected_exp);
        assert!(p.fight_force() > ff_before);

        let user_push = pushes
            .iter()
            .find(|pk| pk.callback_name == "user.updateUser")
            .expect("user.updateUser push");
        assert_eq!(user_push.ret.get("level").and_then(DtoValue::as_u32), Some(expected_lv));
        assert_eq!(user_push.ret.get("exp").and_then(DtoValue::as_u64), Some(expected_exp));
        assert!(user_push.ret.get("fight_force").and_then(DtoValue::as_u64).unwrap() > ff_before);
    }

    #[test]
    fn cb1_copy_pass_tm_pass_and_ecopy_pass_reject_stale_pending_when_exec_or_daily_cap_exhausted() {
        // 1. copy.attack -> drain execution to 0 -> copy.pass rejected without mutating state
        let mut p = PlayerState::new(9301, "Cb1Hero", 1);
        p.level = 30;
        p.execution = 6;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 30;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();
        let mut copy = CopyCampaignEngine::new();
        assert!(copy.attack_stage(&p, 1001, 100101, false).is_ok());
        p.execution = 0;
        assert_eq!(
            copy.pass_stage(&mut p, 1001, 100101, TS).unwrap_err(),
            "not_enough_execution"
        );
        assert_eq!(p.execution, 0);
        // Pending battle was preserved (not consumed by rejected pass); restoring exec lets pass finish.
        p.execution = 6;
        assert!(copy.pass_stage(&mut p, 1001, 100101, TS + 1).is_ok());
        assert_eq!(p.execution, 0);

        // 2. copy.attack -> sweep exhausts daily cap -> copy.pass rejected
        p.execution = 200;
        let cap_100102 = CopyCampaignEngine::max_daily_attacks_for_stage(1001, 100102, false);
        assert!(cap_100102 >= 2);
        // Clear 100102 once (3 stars), then run up to cap - 1
        assert!(copy.attack_stage(&p, 1001, 100102, false).is_ok());
        assert!(copy.pass_stage(&mut p, 1001, 100102, TS + 2).is_ok());
        if cap_100102 > 2 {
            assert!(copy
                .sweep_stage(&mut p, 1001, 100102, cap_100102 - 2, TS + 3)
                .is_ok());
        }
        // At cap - 1: start pending battle, then drain last attempt via sweep
        assert!(copy.attack_stage(&p, 1001, 100102, false).is_ok());
        assert!(copy.sweep_stage(&mut p, 1001, 100102, 1, TS + 4).is_ok());
        assert_eq!(
            copy.pass_stage(&mut p, 1001, 100102, TS + 5).unwrap_err(),
            "attack_limit_reached"
        );
        let ch = copy.get_chapter(p.uid, 1001);
        assert_eq!(
            ch.get("va_copy_info")
                .and_then(|m| m.get("100102"))
                .and_then(|s| s.get("pass"))
                .and_then(DtoValue::as_u32),
            Some(cap_100102)
        );

        // 3. timeMachineCopy.attack -> drain execution / daily cap -> timeMachineCopy.pass rejected
        p.execution = 6;
        assert!(copy.attack_tm_stage(&p, 1001, 100101).is_ok());
        p.execution = 0;
        assert_eq!(
            copy.pass_tm_stage(&mut p, 1001, 100101, TS + 6).unwrap_err(),
            "not_enough_execution"
        );
        p.execution = 2_000;
        assert!(copy.pass_tm_stage(&mut p, 1001, 100101, TS + 7).is_ok());
        let tm_cap = CopyCampaignEngine::max_daily_attacks_for_stage(1001, 100101, true);
        if tm_cap > 2 {
            assert!(copy
                .sweep_stage_ext(&mut p, 1001, 100101, tm_cap - 2, TS + 8, true)
                .is_ok());
        }
        assert!(copy.attack_tm_stage(&p, 1001, 100101).is_ok());
        assert!(copy
            .sweep_stage_ext(&mut p, 1001, 100101, 1, TS + 9, true)
            .is_ok());
        assert_eq!(
            copy.pass_tm_stage(&mut p, 1001, 100101, TS + 10).unwrap_err(),
            "attack_limit_reached"
        );

        // 4. ecopy.attack -> drain execution / daily cap -> ecopy.pass rejected
        p.execution = 12;
        assert!(EliteCopyEngine::attack(&mut copy, &p, 2001, 200101).is_ok());
        p.execution = 5; // < 12
        assert_eq!(
            EliteCopyEngine::pass(&mut copy, &mut p, 2001, 200101, TS + 11).unwrap_err(),
            "not_enough_execution"
        );
        p.execution = 200;
        assert!(EliteCopyEngine::pass(&mut copy, &mut p, 2001, 200101, TS + 12).is_ok());
        let elite_cap = CopyCampaignEngine::max_daily_attacks_for_stage(2001, 200101, false);
        if elite_cap > 2 {
            assert!(EliteCopyEngine::sweep(&mut copy, &mut p, 2001, 200101, elite_cap - 2, TS + 13).is_ok());
        }
        assert!(EliteCopyEngine::attack(&mut copy, &p, 2001, 200101).is_ok());
        assert!(EliteCopyEngine::sweep(&mut copy, &mut p, 2001, 200101, 1, TS + 14).is_ok());
        assert_eq!(
            EliteCopyEngine::pass(&mut copy, &mut p, 2001, 200101, TS + 15).unwrap_err(),
            "attack_limit_reached"
        );
    }

    #[test]
    fn cb2_buy_attack_times_engines_reject_u32_max_overflow_without_wrap() {
        let mut p = PlayerState::new(9302, "OverflowTester", 1);
        p.gold = i64::MAX / 2;

        let mut daily = DailyCopyEngine::default();
        daily.buy_atk_num(&mut p, 1, 1, TS).unwrap();
        assert_eq!(
            daily.buy_atk_num(&mut p, 1, u32::MAX, TS).unwrap_err(),
            "buy_limit_reached"
        );

        let mut babel = BabelTowerEngine::default();
        babel.buy_atk_num(&mut p, 1, TS).unwrap();
        assert_eq!(
            babel.buy_atk_num(&mut p, u32::MAX, TS).unwrap_err(),
            "buy_limit_reached"
        );

        let mut dota = DotaTowerEngine::default();
        for mode in [0u32, 1, 2] {
            dota.buy_atk_num(&mut p, mode, 1, TS).unwrap();
            assert_eq!(
                dota.buy_atk_num(&mut p, mode, u32::MAX, TS).unwrap_err(),
                "buy_limit_reached"
            );
        }

        let mut awake = AwakeCopyEngine::default();
        awake.buy_num(&mut p, 1, TS).unwrap();
        assert_eq!(
            awake.buy_num(&mut p, u32::MAX, TS).unwrap_err(),
            "buy_limit_reached"
        );

        let mut rebel = WorldBossAndRebelEngine::new();
        rebel.buy_rebel_atk_num(&mut p, 1, TS).unwrap();
        assert_eq!(
            rebel.buy_rebel_atk_num(&mut p, u32::MAX, TS).unwrap_err(),
            "buy_limit_reached"
        );

        let mut devil = DevilCopyEngine::default();
        devil.buy_attack_times(&mut p, 1, TS).unwrap();
        assert_eq!(
            devil.buy_attack_times(&mut p, u32::MAX, TS).unwrap_err(),
            "buy_limit_reached"
        );

        let mut soaring = SoaringCopyEngine::default();
        soaring.buy_attack_times(&mut p, 1, TS).unwrap();
        assert_eq!(
            soaring.buy_attack_times(&mut p, u32::MAX, TS).unwrap_err(),
            "buy_limit_reached"
        );

        let mut arena = ArenaEngine::new();
        arena.buy_atk_num(&mut p, 1, TS).unwrap();
        assert_eq!(
            arena.buy_atk_num(&mut p, u32::MAX, TS).unwrap_err(),
            "buy_limit_reached"
        );
    }

    #[test]
    fn cb3_arena_challenge_and_sweep_enforce_daily_limit_until_bought() {
        let mut p = PlayerState::new(9303, "ArenaCapTester", 201);
        p.level = 50;
        p.gold = 1_000;
        p.roster.heroes.get_mut(&10_000_001).unwrap().level = 50;
        p.roster
            .heroes
            .get_mut(&10_000_001)
            .unwrap()
            .recalculate_stats();
        let mut copy = CopyCampaignEngine::new();
        let mut arena = ArenaEngine::new();

        // Exhaust 18 of 20 free daily attempts via challenge, then 3-sweep must be rejected cleanly
        let mut my_pos = arena
            .enter_arena(&p)
            .get("position")
            .and_then(DtoValue::as_u32)
            .unwrap();
        for _ in 0..18 {
            let target = if my_pos == 1 { 2 } else { my_pos - 1 };
            let (ch_ret, _, _) = arena.challenge(&mut p, target, &mut copy, TS).unwrap();
            my_pos = ch_ret
                .get("position")
                .and_then(DtoValue::as_u32)
                .unwrap_or(my_pos);
        }
        let sweep_target = if my_pos == 1 { 2 } else { my_pos - 1 };
        assert_eq!(
            arena.sweep(&mut p, sweep_target, 3, TS).unwrap_err(),
            "attack_limit_reached"
        );
        // 2-sweep consumes remaining 2 free attempts (20/20)
        assert!(arena.sweep(&mut p, sweep_target, 2, TS).is_ok());
        // 21st challenge and 1-sweep both fail until extra times are bought
        assert_eq!(
            arena.challenge(&mut p, sweep_target, &mut copy, TS).unwrap_err(),
            "attack_limit_reached"
        );
        assert_eq!(
            arena.sweep(&mut p, sweep_target, 1, TS).unwrap_err(),
            "attack_limit_reached"
        );

        // Buying 1 extra pack grants exactly 5 more challenges (`arena.db` buy_times = 5)
        let (buy_ret, _) = arena.buy_atk_num(&mut p, 1, TS).unwrap();
        assert_eq!(buy_ret.get("buy_num").and_then(DtoValue::as_u32), Some(1));
        for _ in 0..5 {
            let target = if my_pos == 1 { 2 } else { my_pos - 1 };
            let (ch_ret, _, _) = arena.challenge(&mut p, target, &mut copy, TS).unwrap();
            my_pos = ch_ret
                .get("position")
                .and_then(DtoValue::as_u32)
                .unwrap_or(my_pos);
        }
        let over_target = if my_pos == 1 { 2 } else { my_pos - 1 };
        assert_eq!(
            arena.challenge(&mut p, over_target, &mut copy, TS).unwrap_err(),
            "attack_limit_reached"
        );

        // DevilCopy / SoaringCopy reject re-clearing an already-cleared stage in the same chapter
        let mut devil = DevilCopyEngine::default();
        assert!(devil.pass(&mut p, 1, &mut copy, TS).is_ok());
        assert_eq!(
            devil.pass(&mut p, 1, &mut copy, TS).unwrap_err(),
            "stage_already_cleared"
        );
        let mut soaring = SoaringCopyEngine::default();
        assert!(soaring.pass(&mut p, 1, &mut copy, TS).is_ok());
        assert_eq!(
            soaring.pass(&mut p, 1, &mut copy, TS).unwrap_err(),
            "stage_already_cleared"
        );
    }

    #[test]
    fn rem2_reset_atk_num_and_copy_box_reject_invalid_stage_before_gold_and_rem1_atomicity() {
        let mut copy = CopyCampaignEngine::default();
        let mut p = PlayerState::new(777, "CopyTester", 1);
        p.gold = 50_000;
        p.vip = 10;

        for (cid, sid, is_tm) in [(0, 0, false), (1001, 0, false), (1001, 999_999, true)] {
            assert_eq!(
                copy.reset_attack_count_ext(&mut p, cid, sid, TS, is_tm).unwrap_err(),
                "invalid_copy_stage"
            );
            assert_eq!(p.gold, 50_000);
        }
        assert_eq!(
            EliteCopyEngine::reset(&mut copy, &mut p, 2001, 0, TS).unwrap_err(),
            "invalid_copy_stage"
        );
        assert_eq!(p.gold, 50_000);
        assert_eq!(
            copy.fetch_chapter_prize_ext(&mut p, 0, 1, TS, false).unwrap_err(),
            "invalid_copy_stage"
        );
        assert_eq!(
            copy.fetch_stage_box_reward_ext(&mut p, 1001, 0, TS, false).unwrap_err(),
            "invalid_copy_stage"
        );
        assert_eq!(
            copy.battle_fail_ext(p.uid, 1001, 0, false).unwrap_err(),
            "invalid_copy_stage"
        );

        // REM-1 atomicity on bag_full for SignAndOnlineService and TmTreasureBoxEngine
        assert!(p.bag.add_item(19_178, 5, TS).is_ok());
        for cat in crate::player::BagCategory::ALL {
            p.bag.grid_max.insert(cat, if cat == crate::player::BagCategory::Item { 1 } else { 0 });
        }
        let gold_before = p.gold;
        let key_before = p.bag.count_by_tid(19_178);

        let mut tm_box = TmTreasureBoxEngine::default();
        assert_eq!(tm_box.open_box(&mut p, 1, Some(1), TS).unwrap_err(), "bag_full");
        assert_eq!(p.gold, gold_before);
        assert_eq!(p.bag.count_by_tid(19_178), key_before);
        assert_eq!(tm_box.boxes.get(&p.uid).map_or(0, |v| v[0].1), 0);

        let mut sign = SignAndOnlineService::default();
        assert!(sign.sign_today(&mut p, TS).is_ok());
        let gold_after_sign = p.gold;
        assert_eq!(sign.gain_acc_sign_reward(&mut p, 1, TS).unwrap_err(), "bag_full");
        assert!(sign.acc_sign_claimed.get(&p.uid).is_none_or(|s| s.is_empty()));
        assert_eq!(p.gold, gold_after_sign);

        assert_eq!(sign.super_checkin_fetch_reward(&mut p, TS).unwrap_err(), "bag_full");
        assert_eq!(sign.super_checkin_acc.get(&p.uid).copied().unwrap_or(0), 0);
        assert_eq!(p.gold, gold_after_sign);
    }

    #[test]
    fn rem5_daily_copy_pass_and_sweep_are_atomic_on_bag_full() {
        let mut copy = CopyCampaignEngine::default();
        let mut daily = DailyCopyEngine::default();
        let mut p = PlayerState::new(888, "DailyCopyAtomicTester", 1);
        p.level = 50;
        p.gold = 50_000;

        // Fill Treasure sub-bag to 200/200 (matching live `bridge.rs` `Treasure` capacity = 200)
        p.bag
            .grid_max
            .insert(crate::player::BagCategory::Treasure, 200);
        assert!(p.bag.add_item(181_002, 200, TS).is_ok());
        assert!(p.bag.is_category_full(crate::player::BagCategory::Treasure));

        // Path A1: `copy_daily.pass` on first clear (`copy_type=3, point=301`) -> `bag_full`
        assert!(daily.attack(&p, 3, 301, &mut copy).is_ok());
        assert!(daily.pending.contains_key(&p.uid));
        let info_before = daily.get_info(p.uid, Some(3));
        assert_eq!(info_before.get("last_num").and_then(DtoValue::as_u32), Some(2));
        assert_eq!(
            info_before.get("pass").and_then(DtoValue::as_array).map(<[_]>::len),
            Some(0)
        );

        assert_eq!(daily.pass(&mut p, 3, 301, TS).unwrap_err(), "bag_full");
        assert!(
            daily.pending.contains_key(&p.uid),
            "pending must remain intact after bag_full"
        );
        let info_after_fail = daily.get_info(p.uid, Some(3));
        assert_eq!(
            info_after_fail.get("last_num").and_then(DtoValue::as_u32),
            Some(2),
            "last_num must not drop on bag_full"
        );
        assert_eq!(
            info_after_fail.get("pass").and_then(DtoValue::as_array).map(<[_]>::len),
            Some(0),
            "passed_points must not be marked on bag_full"
        );

        // Free 1 treasure slot -> first clear succeeds cleanly
        let (t_start, t_end) = crate::player::BagCategory::Treasure.gid_range();
        let freed_gid = *p
            .bag
            .slots
            .range(t_start..=t_end)
            .next()
            .expect("has treasure")
            .0;
        p.bag.slots.remove(&freed_gid);
        let (pass_ok, _) = daily.pass(&mut p, 3, 301, TS).expect("pass after freeing 1 slot");
        assert_eq!(pass_ok.get("last_num").and_then(DtoValue::as_u32), Some(2));
        assert!(!daily.pending.contains_key(&p.uid));

        // `pass` added 1x 181_001 into the freed slot, so `Treasure` is back at 200/200;
        // test replay `pass` + `sweep`
        assert!(daily.attack(&p, 3, 301, &mut copy).is_ok());
        assert_eq!(daily.pass(&mut p, 3, 301, TS).unwrap_err(), "bag_full");
        assert!(daily.pending.contains_key(&p.uid));
        assert_eq!(
            daily.get_info(p.uid, Some(3)).get("last_num").and_then(DtoValue::as_u32),
            Some(2)
        );

        // Path B: `sweep` on 200/200 full treasure bag preserves `last_num == 2`
        assert_eq!(daily.sweep(&mut p, 3, 301, TS).unwrap_err(), "bag_full");
        assert_eq!(
            daily.get_info(p.uid, Some(3)).get("last_num").and_then(DtoValue::as_u32),
            Some(2)
        );

        // Free 1 slot -> sweep succeeds and decrements `last_num` 2 -> 1
        let freed_gid2 = *p
            .bag
            .slots
            .range(t_start..=t_end)
            .next()
            .expect("has treasure")
            .0;
        p.bag.slots.remove(&freed_gid2);
        let (sweep_ok, _) = daily.sweep(&mut p, 3, 301, TS).expect("sweep after freeing 1 slot");
        assert_eq!(sweep_ok.get("last_num").and_then(DtoValue::as_u32), Some(1));
    }

    #[test]
    fn rem5_all_battle_copy_siblings_are_atomic_on_bag_full() {
        let mut copy = CopyCampaignEngine::default();
        let mut p = PlayerState::new(889, "SiblingAtomicTester", 1);
        p.level = 60;
        p.gold = 50_000;
        p.online_accum_secs = 20_000;

        // Seed 2x 19_186 in Item bag and lock Item grid_max = 1 so consuming 1x still leaves the slot occupied
        // and adding 10_015 fails with `bag_full`
        assert!(p.bag.add_item(19_186, 2, TS).is_ok());
        for cat in crate::player::BagCategory::ALL {
            p.bag
                .grid_max
                .insert(cat, if cat == crate::player::BagCategory::Item { 1 } else { 0 });
        }

        // 1. CopyCampaignEngine::fetch_fresher_reward
        assert_eq!(copy.fetch_fresher_reward(&mut p, TS).unwrap_err(), "bag_full");
        assert_eq!(copy.fresher_reward_index.get(&p.uid).copied().unwrap_or(0), 0);

        // 2. DotaTowerEngine::{pass, open_box_ext, quick_sweep, one_key_sweep_normal_tower}
        let mut dota = DotaTowerEngine::default();
        assert_eq!(dota.pass(&mut p, 0, 5, true, TS).unwrap_err(), "bag_full");
        assert!(!dota.players.contains_key(&p.uid));
        assert_eq!(dota.open_box_ext(&mut p, false, TS).unwrap_err(), "bag_full");
        assert!(!dota.players.contains_key(&p.uid));
        dota.players.entry(p.uid).or_default().normal_max_layer = 5;
        assert_eq!(dota.quick_sweep(&mut p, false, TS).unwrap_err(), "bag_full");
        assert_eq!(dota.players[&p.uid].normal_layer, 0);
        assert_eq!(
            dota.one_key_sweep_normal_tower(&mut p, true, TS).unwrap_err(),
            "bag_full"
        );
        assert_eq!(dota.players[&p.uid].normal_layer, 0);

        // 3. AwakeCopyEngine::quick_battle
        let mut awake = AwakeCopyEngine::default();
        assert_eq!(awake.quick_battle(&mut p, 1, &mut copy, TS).unwrap_err(), "bag_full");
        assert_eq!(awake.left_attack_num.get(&p.uid).copied().unwrap_or(3), 3);
        assert!(awake.passed.get(&p.uid).is_none_or(|s| s.is_empty()));

        // 4. DiscoverEngine::receive_patrol_reward
        let mut discover = DiscoverEngine::default();
        assert!(discover.patrol(p.uid, 1, TS).is_ok());
        assert_eq!(discover.receive_patrol_reward(&mut p, 1, TS).unwrap_err(), "bag_full");
        assert!(discover.patrolling_cities.contains_key(&(p.uid, 1)));

        // 5. DevilCopyEngine::pass
        let mut devil = DevilCopyEngine::default();
        assert_eq!(devil.pass(&mut p, 1, &mut copy, TS).unwrap_err(), "bag_full");
        assert!(devil
            .states
            .get(&p.uid)
            .is_none_or(|s| s.cleared_ids.is_empty()));

        // 6. ArenaEngine::{tm_rec_rank_reward, tm_challenge_winner}
        let mut arena = ArenaEngine::default();
        assert_eq!(arena.tm_rec_rank_reward(&mut p, 0, TS).unwrap_err(), "bag_full");
        assert!(arena
            .tm_claimed_rank_days
            .get(&p.uid)
            .is_none_or(|s| s.is_empty()));
        let empty_players = BTreeMap::new();
        arena.tm_atk_num.insert(p.uid, 2);
        assert_eq!(
            arena
                .tm_challenge_winner(&mut p, "pid_1", &empty_players, &mut copy, TS)
                .unwrap_err(),
            "bag_full"
        );
        assert_eq!(
            p.bag.count_by_tid(19_186),
            2,
            "19_186 ticket must not be consumed on bag_full"
        );
        assert_eq!(arena.tm_atk_num.get(&p.uid).copied(), Some(2));
        assert_eq!(arena.tm_defend_num.get(&p.uid).copied().unwrap_or(0), 0);

        // 7. TmProgressEngine::receive_reward
        let mut tm_prog = TmProgressEngine::default();
        assert_eq!(
            tm_prog
                .receive_reward(&mut p, 100_110, 20, 301, TS)
                .unwrap_err(),
            "bag_full"
        );
        assert!(tm_prog
            .claimed
            .get(&p.uid)
            .is_none_or(|s| s.is_empty()));

        // 8. SignAndOnlineService::fetch_online_reward (tier 1 grants Item 22102)
        let mut sign = SignAndOnlineService::default();
        assert_eq!(sign.fetch_online_reward(&mut p, 1, TS).unwrap_err(), "bag_full");
        assert!(sign
            .claimed_online_tiers
            .get(&p.uid)
            .is_none_or(|s| s.is_empty()));

        // 9. DailyTaskEngine::receive_active_point
        let mut daily_task = DailyTaskEngine::default();
        daily_task.active_points.insert(p.uid, 100);
        assert_eq!(
            daily_task.receive_active_point(&mut p, 20, TS).unwrap_err(),
            "bag_full"
        );
        assert!(daily_task
            .claimed_score_boxes
            .get(&p.uid)
            .is_none_or(|s| s.is_empty()));

        // 10. AchievementEngine::receive_achievement_point_prize
        let mut ach = AchievementEngine::default();
        assert_eq!(
            ach.receive_achievement_point_prize(&mut p, 1, TS).unwrap_err(),
            "bag_full"
        );
        assert!(ach.claimed_boxes.get(&p.uid).is_none_or(|s| s.is_empty()));

        // Restore bag capacity and verify previously-failed calls now succeed!
        for cat in crate::player::BagCategory::ALL {
            p.bag.grid_max.insert(cat, 300);
        }
        assert!(copy.fetch_fresher_reward(&mut p, TS).is_ok());
        assert_eq!(copy.fresher_reward_index.get(&p.uid).copied(), Some(1));
        assert!(discover.receive_patrol_reward(&mut p, 1, TS).is_ok());
        assert!(!discover.patrolling_cities.contains_key(&(p.uid, 1)));
        assert!(arena
            .tm_challenge_winner(&mut p, "pid_1", &empty_players, &mut copy, TS)
            .is_ok());
        assert_eq!(p.bag.count_by_tid(19_186), 1);
        assert_eq!(arena.tm_atk_num.get(&p.uid).copied(), Some(3));
        assert!(sign.fetch_online_reward(&mut p, 1, TS).is_ok());
        assert!(daily_task.receive_active_point(&mut p, 20, TS).is_ok());
        assert!(ach.receive_achievement_point_prize(&mut p, 1, TS).is_ok());
    }
}
