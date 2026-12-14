//! Steam 1.163 native layout bindings and game-owned memory helpers.
//!
//! Uses `highfleet-rs` (`05c6207`) for `Profile`, `Creature`, `CVec`, `EscadraString`,
//! and `SentinelList` layout contracts, while strictly delegating string/vector
//! allocation and destruction to HighFleet's own CRT functions so game-owned
//! memory is never allocated or freed by Rust's allocator.
//!
//! Supporting RE findings:
//! - `hf_notes/docs/findings/strategy/enemy-ship-pools.md`
//! - `hf_notes/docs/findings/strategy/mercenary-ships.md`
//! - `hf_notes/docs/structures.md`

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::mem::{offset_of, size_of};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
use windows_sys::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION};

pub use highfleet::general::{CVec, EscadraString, Node, SentinelList};
pub use highfleet::v1_163::{Creature, Profile};

/// Compile-time assertions pinning the Steam 1.163 native layout contract.
const _: () = {
    assert!(size_of::<EscadraString>() == 0x20);
    assert!(size_of::<CVec<usize>>() == 0x18);
    assert!(size_of::<SentinelList<usize>>() == 0x10);
    assert!(size_of::<Profile>() == 0x5e8);
    assert!(offset_of!(Profile, hardmode) == 0x165);
    assert!(offset_of!(Profile, endwar) == 0x2e9);
    assert!(size_of::<Creature>() == 0x1a50);
    assert!(offset_of!(Creature, planes) == 0x14c8);
    assert!(offset_of!(Creature, fuel) == 0x1638);
    assert!(offset_of!(Creature, fuel_capacity) == 0x1640);
    assert!(offset_of!(Creature, parts) == 0x1330);
    assert!(offset_of!(Node, id) == 0x78);
};

/// `Profile::hardmode` byte (`+0x165`).
pub const PROFILE_HARDMODE_OFFSET: usize = offset_of!(Profile, hardmode);
/// `Profile::endwar` byte (`+0x2e9`, set to `1` when Nuclear War / Khiva defense begins).
pub const PROFILE_ENDWAR_OFFSET: usize = offset_of!(Profile, endwar);

/// `Node::children` (`SentinelList` head pointer at `+0x100`) and count (`+0x108`).
const NODE_CHILDREN_OFFSET: usize = offset_of!(Node, children);
/// `Link::target` (`+0x8` inside `Link`, or `owner` link on child `Body` at `+0xb8`).
const CHILD_DATA_OWNER_CREATURE_OFFSET: usize = 0xb8;

/// `Creature` fields uncovered by `highfleet-rs` (verified in `Ship_LoadSeriaAndMarkPrize`
/// `0x1401b0950..0x1401b0a24` and `spawnTradeConvoy?` `0x1402087de..0x140208803`):
pub const CREATURE_SHIP_NAME_OFFSET: usize = 0xa90;
pub const CREATURE_PLAYABLE_OFFSET: usize = 0xad0;
pub const CREATURE_PRIZE_OFFSET: usize = 0xc19;
pub const CREATURE_PLANES_VEC_OFFSET: usize = offset_of!(Creature, planes);
pub const CREATURE_COMBAT_VALUE_OFFSET: usize = 0x15f8;
pub const CREATURE_AIRSPEED_OFFSET: usize = 0x1614;
pub const CREATURE_FUEL_TOTAL_OFFSET: usize = offset_of!(Creature, fuel);
pub const CREATURE_FUEL_CAPACITY_OFFSET: usize = offset_of!(Creature, fuel_capacity);
pub const CREATURE_FUEL_NEED_CR_OFFSET: usize = 0x1650;

/// `AiWeaponController`'s ground-mode gun-range cap (`700.0f`), loaded into
/// `XMM10` at `0x14007b92f` and compared at `0x14007ba32` / `0x14007bd03`.
pub const GROUND_FIRE_RANGE_CONSTANT: usize = 0x1_4035_2840;

/// Reads the native ground-mode gun-range cap, or `None` when unreadable.
pub unsafe fn native_ground_fire_range() -> Option<f32> {
    read_checked::<f32>(GROUND_FIRE_RANGE_CONSTANT)
}

/// `Escadra` child-property list head (`Node::children` at `+0x100`).
const ESCADRA_CHILDREN_HEAD_OFFSET: usize = 0x100;

/// `Location` position (`Vec2` at `+0x150`, uncovered by `highfleet-rs`; see `structures.md`).
pub const LOCATION_POS_OFFSET: usize = 0x150;

/// `Profile::locations` vector begin (`+0x210`, end at `+0x218`) — the city list
/// scanned by the campaign Strike Group spawn loop (`0x14028fbb9`/`0x14028fbb2`
/// and the per-location filter checks `0x14028fbd8`/`0x14028fbe1` in
/// `restOfEventsPrologueAntIsaiah`).
pub const PROFILE_LOCATIONS_OFFSET: usize = 0x210;

/// `Location` eligibility filter fields used by the campaign SG / convoy spawn
/// scans: dword `+0x2e8 >= 2` (`0x14028fbd8`) and float `+0x248 != 0.0`
/// (`0x14028fbe1`, same checks in the convoy loop at `0x14028ff70`/`0x14028ff79`).
pub const LOCATION_KIND_STATE_OFFSET: usize = 0x2e8;
pub const LOCATION_FLAG_OFFSET: usize = 0x248;

/// Returns the active `Profile*` (`Get_Profile_` `0x140292a90`), or 0 when uninitialized.
pub unsafe fn get_profile() -> usize {
    // SAFETY: `FN_GET_PROFILE` returns the active `Profile*` (or 0 if uninitialized).
    let get_profile_fn: GetProfileFn = std::mem::transmute(FN_GET_PROFILE);
    get_profile_fn()
}

/// Stable per-city key used to choose a ground-defense design.
///
/// The key is derived from the city's name and position, never from an id: the
/// 2026-12-14 16:25 log shows the in-memory `Location` ids are regenerated on
/// every city load (GABBATHA was logged with five different ids in one run, and
/// none of them match `profile.seria`), while the name and position stay put.
pub struct GroundCityKey {
    /// Value hashed into the pool index; stable across city loads for one city.
    pub key: u64,
    /// City name as read from the battle location (may be empty).
    pub name: String,
    /// Which source produced `key`.
    pub source: &'static str,
}

/// FNV-1a over the raw name bytes.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Hashes a city name and its rounded position, so the key survives id
/// regeneration and still separates cities that share a name (the `HIDDEN` ones).
fn city_key(name: &str, position: Option<Vec2>) -> u64 {
    let mut bytes = Vec::with_capacity(name.len() + 17);
    bytes.extend_from_slice(name.as_bytes());
    bytes.push(b'|');
    match position {
        Some(position) => {
            bytes.extend_from_slice(&(position.x.round() as i64).to_le_bytes());
            bytes.extend_from_slice(&(position.y.round() as i64).to_le_bytes());
        }
        None => bytes.extend_from_slice(b"nopos"),
    }
    fnv1a64(&bytes)
}

/// Returns the stable key of the city supplying ground-defense slots to this battle.
///
/// The battle `Location` at `BATTLE_LOCATION_GLOBAL` (`CURRENT_LOCATION`, set by
/// `LoadCity?` `0x14026361c` from `city + 0x340`) is rebuilt on every city load and
/// the in-memory `Location` ids are regenerated with it, so no id is stable. The
/// key is a hash of the city name and position, taken from the profile city at the
/// same position, then the profile city with the same name, then the battle
/// location itself; only when no name can be read does it fall back to the id.
///
/// # Safety
/// Call on the game thread at the ground-defense clone sites. On the city branch
/// those callers have already read `m_aad` through the same live Location pointer.
pub unsafe fn ground_defense_city_key() -> Option<GroundCityKey> {
    if read_checked::<u8>(SCENARIO_GROUND_DEFENSE_MODE)? != 0 {
        return None;
    }
    let location = read_checked::<usize>(BATTLE_LOCATION_GLOBAL)?;
    if location == 0 {
        return None;
    }

    let name = read_escadra_string_lossy(location + NODE_NAME_OFFSET).unwrap_or_default();
    let battle_id = read_checked::<u64>(location + offset_of!(Node, id)).unwrap_or(0);
    let battle_pos = read_checked::<Vec2>(location + LOCATION_POS_OFFSET);

    if let Some((city_name, city_pos)) =
        profile_city_for_battle_location(location, MatchBy::Position)
    {
        log_ground_city_diagnostic(&name, battle_pos, battle_id, "profile position");
        return Some(GroundCityKey {
            key: city_key(&city_name, city_pos),
            name,
            source: "profile position",
        });
    }
    if !name.is_empty() {
        if let Some((city_name, city_pos)) =
            profile_city_for_battle_location(location, MatchBy::Name)
        {
            log_ground_city_diagnostic(&name, battle_pos, battle_id, "profile name");
            return Some(GroundCityKey {
                key: city_key(&city_name, city_pos),
                name,
                source: "profile name",
            });
        }
        log_ground_city_diagnostic(&name, battle_pos, battle_id, "battle name");
        return Some(GroundCityKey {
            key: city_key(&name, battle_pos),
            name,
            source: "battle name",
        });
    }
    log_ground_city_diagnostic(&name, battle_pos, battle_id, "battle id");
    Some(GroundCityKey {
        key: battle_id,
        name,
        source: "battle id",
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchBy {
    Position,
    Name,
}

/// Finds the profile city matching a battle `Location*` by position or by name.
unsafe fn profile_city_for_battle_location(
    battle_location: usize,
    how: MatchBy,
) -> Option<(String, Option<Vec2>)> {
    const POSITION_TOLERANCE: f32 = 1.0;
    const MAX_PROFILE_CITIES: usize = 4096;

    let profile = get_profile();
    if profile == 0 {
        return None;
    }
    let begin = read_checked::<usize>(profile + PROFILE_LOCATIONS_OFFSET)?;
    let end = read_checked::<usize>(profile + PROFILE_LOCATIONS_OFFSET + 8)?;
    if begin == 0 || end < begin {
        return None;
    }
    let slots = ((end - begin) / 8).min(MAX_PROFILE_CITIES);

    let battle_pos = read_checked::<Vec2>(battle_location + LOCATION_POS_OFFSET);
    let battle_name = match how {
        MatchBy::Name => read_escadra_string_lossy(battle_location + NODE_NAME_OFFSET)?,
        MatchBy::Position => String::new(),
    };

    for i in 0..slots {
        let city = read_checked::<usize>(begin + i * 8).unwrap_or(0);
        if city == 0 {
            continue;
        }
        let matches = match how {
            MatchBy::Position => {
                let Some(position) = read_checked::<Vec2>(city + LOCATION_POS_OFFSET) else {
                    continue;
                };
                battle_pos.is_some_and(|battle| {
                    (position.x - battle.x).abs() <= POSITION_TOLERANCE
                        && (position.y - battle.y).abs() <= POSITION_TOLERANCE
                })
            }
            MatchBy::Name => read_escadra_string_lossy(city + NODE_NAME_OFFSET)
                .is_some_and(|name| name == battle_name),
        };
        if !matches {
            continue;
        }
        let city_name = read_escadra_string_lossy(city + NODE_NAME_OFFSET).unwrap_or_default();
        let city_pos = read_checked::<Vec2>(city + LOCATION_POS_OFFSET);
        return Some((city_name, city_pos));
    }
    None
}

/// Logs the battle location and the first profile cities once, so a failed match
/// can be diagnosed from the log instead of guessed.
unsafe fn log_ground_city_diagnostic(
    battle_name: &str,
    battle_pos: Option<Vec2>,
    battle_id: u64,
    source: &str,
) {
    static LOGGED: OnceLock<()> = OnceLock::new();
    if LOGGED.set(()).is_err() {
        return;
    }
    let pos = battle_pos.map_or_else(
        || "unreadable".to_string(),
        |p| format!("({:.1}, {:.1})", p.x, p.y),
    );
    log::info!(
        "hf_hee: ground city key from {source}: battle name {battle_name:?} pos {pos} id {battle_id:#x}"
    );

    let profile = get_profile();
    let (Some(begin), Some(end)) = (
        read_checked::<usize>(profile + PROFILE_LOCATIONS_OFFSET),
        read_checked::<usize>(profile + PROFILE_LOCATIONS_OFFSET + 8),
    ) else {
        log::info!("hf_hee: ground city diagnostic: profile locations unreadable");
        return;
    };
    if begin == 0 || end < begin {
        log::info!("hf_hee: ground city diagnostic: empty profile location vector");
        return;
    }
    let slots = ((end - begin) / 8).min(4096);
    log::info!("hf_hee: ground city diagnostic: {slots} profile cities");
    for i in 0..slots.min(5) {
        let city = read_checked::<usize>(begin + i * 8).unwrap_or(0);
        if city == 0 {
            continue;
        }
        let name = read_escadra_string_lossy(city + NODE_NAME_OFFSET).unwrap_or_default();
        let position = read_checked::<Vec2>(city + LOCATION_POS_OFFSET);
        let pos = position.map_or_else(
            || "unreadable".to_string(),
            |p| format!("({:.1}, {:.1})", p.x, p.y),
        );
        let id = read_checked::<u64>(city + offset_of!(Node, id)).unwrap_or(0);
        log::info!("hf_hee: ground city diagnostic: profile[{i}] {name:?} pos {pos} id {id:#x}");
    }
}

/// Prepares a kind-2 AA vehicle for the shared aim/fire tail.
///
/// The normal ship path selects the weapon-mount facing joint (`+0xb10`) before
/// `AiWeaponController` runs, and that controller skips all aiming and firing
/// while the link is empty. Ground vehicles bypass that path, so set it here.
///
/// # Safety
/// `creature` is null or a live ground-defense `Creature` on the AI tick thread.
pub unsafe fn prepare_ground_defense_ai(creature: *mut Creature) {
    if creature.is_null() {
        return;
    }
    // SAFETY: Steam 1.163 helpers; both operate on the live creature and its
    // registered joints/links only.
    let select_facing: unsafe extern "C" fn(usize) -> usize =
        std::mem::transmute(0x1_4006_c100usize);
    let set_link: unsafe extern "C" fn(usize, usize) -> usize =
        std::mem::transmute(0x1_4019_4de0usize);
    let facing = select_facing(creature as usize);
    set_link(creature as usize + CREATURE_FACING_LINK_OFFSET, facing);
}

/// `Creature` weapon-mount facing `Link` written before weapon control runs.
pub const CREATURE_FACING_LINK_OFFSET: usize = 0xb10;

/// Snapshot of the first ground vehicle's weapon state for the activation log.
///
/// # Safety
/// Same contract as [`prepare_ground_defense_ai`]; all reads are bounds-checked
/// scalar reads of live creature/part memory.
pub unsafe fn ground_defense_weapon_snapshot(creature: *mut Creature) -> Option<String> {
    let base = creature as usize;
    let facing = read_checked::<usize>(base + CREATURE_FACING_LINK_OFFSET + 8)?;
    let target = read_checked::<usize>(base + CREATURE_TARGET_LINK_OFFSET + 8)?;
    let self_pos = read_checked::<Vec2>(base + CREATURE_WORLD_POS_OFFSET)?;
    let target_pos = if target != 0 {
        read_checked::<Vec2>(target + CREATURE_WORLD_POS_OFFSET).unwrap_or(self_pos)
    } else {
        self_pos
    };
    let dx = target_pos.x - self_pos.x;
    let dy = target_pos.y - self_pos.y;
    let distance = (dx * dx + dy * dy).sqrt();
    let ground = read_checked::<u8>(base + CREATURE_GROUND_MODE_OFFSET).unwrap_or(0);
    // aaGuns0 is a CVec<Link>: begin at +0x13a8, first Link's node at begin+8.
    let guns_begin = read_checked::<usize>(base + CREATURE_GUNS0_OFFSET).unwrap_or(0);
    let gun = if guns_begin != 0 {
        read_checked::<usize>(guns_begin + 8).unwrap_or(0)
    } else {
        0
    };
    let (loaded, reserve, ammo_slot) = if gun != 0 {
        (
            read_checked::<i32>(gun + 0x860).unwrap_or(-1),
            read_checked::<i32>(gun + 0x858).unwrap_or(-1),
            read_checked::<i32>(gun + 0x850).unwrap_or(-1),
        )
    } else {
        (-1, -1, -1)
    };
    Some(format!(
        "facing {facing:#x}, target {target:#x}, distance {distance:.0}, ground {ground}, \
         gun loaded {loaded} reserve {reserve} ammo slot {ammo_slot}"
    ))
}

/// `Creature` target link (`field14_0xaf8`) and world position (`+0x1840`).
const CREATURE_TARGET_LINK_OFFSET: usize = 0xaf8;
const CREATURE_WORLD_POS_OFFSET: usize = 0x1840;
/// `Body` ground-defense flag (`+0x228`) and first AA gun list (`+0x13a8`).
const CREATURE_GROUND_MODE_OFFSET: usize = 0x228;
const CREATURE_GUNS0_OFFSET: usize = 0x13a8;

/// Seats a newly spawned city AA vehicle using the same gear-pose and terrain
/// routines as the native city landing path (`Player_SpawnShipsForCurrentLocation`).
///
/// # Safety
/// `creature` is null or the live result of `Creature_SpawnFromTemplate`, with
/// its game-owned parts and joints still registered. Call on the spawn task
/// before control returns to the battle update; the game retains ownership.
pub unsafe fn seat_ground_defense(creature: *mut Creature) {
    if creature.is_null() || ground_defense_city_key().is_none() {
        return;
    }

    // SAFETY: The part vector is embedded in the live Creature. Only read its
    // scalar header; the native placement routine borrows the original vector.
    let parts = (creature as usize) + offset_of!(Creature, parts);
    let Some(begin) = read_checked::<usize>(parts) else {
        return;
    };
    let Some(end) = read_checked::<usize>(parts + size_of::<usize>()) else {
        return;
    };
    if begin == 0 || end <= begin {
        return;
    }

    // SAFETY: These are the Steam 1.163 native landing routines. They use the
    // registered spawn's bridge, joints, parts and the active terrain fixtures.
    let snap_deployed_gear: unsafe extern "C" fn(*mut Creature, u8) -> u8 =
        std::mem::transmute(0x1_4022_c010usize);
    let seat_on_terrain: unsafe extern "C" fn(usize, u8, u8) =
        std::mem::transmute(0x1_4022_2510usize);
    if snap_deployed_gear(creature, 0) != 0 {
        // The landing helper sets each leg to deployed, but leaves the
        // Creature's aggregate gear mode to its caller (landing-legs.md).
        const GEAR_MODE_OFFSET: usize = 0xb48;
        const DEPLOYED: i32 = 3;
        *((creature as usize + GEAR_MODE_OFFSET) as *mut i32) = DEPLOYED;
    }
    // One vertical pass (no terrain pitch), against ground/platforms only.
    seat_on_terrain(parts, 0, 1);
}

/// `NPC::m_ship_first` (`EscadraString` at `+0xd0`, uncovered by `highfleet-rs`;
/// verified from `Npc_RegisterProperties` `0x14023fbd0`).
pub const NPC_SHIP_FIRST_OFFSET: usize = 0xd0;

/// Global `HGE` singleton pointer (`0x143a119e0`).
const HGE_GLOBAL: usize = 0x1_43a1_19e0;
/// Global `LIB_SHIPS` library `Node*` (`0x143a13a70`, loaded from `Objects/Designs/*.seria`).
const LIB_SHIPS_GLOBAL: usize = 0x1_43a1_3a70;
/// Location* used by both `SCR_COMBAT` and `Precombat_BuildCardLayout` for `m_aad`.
const BATTLE_LOCATION_GLOBAL: usize = 0x1_43a1_1940;
/// When set, the same callers use a scenario roster count instead of the city.
pub const SCENARIO_GROUND_DEFENSE_MODE: usize = 0x1_47fc_6f80;
/// Virtual slot `+0xb8` on `Node`: `FindChildByName(this, cstr) -> Node*`.
const NODE_VTBL_FIND_CHILD_BY_NAME: usize = 0xb8;

/// `CopyString(dst, cstr, len)` (`0x1400056e0`): assigns `len` bytes into an
/// **already-initialized** `EscadraString` using the game's allocator.
const FN_COPY_STRING: usize = 0x1_4000_56e0;
/// `String_Tidy(str)` (`0x140006d70`): frees any heap buffer on an
/// `EscadraString` with the game's `free` and resets it to empty SSO.
const FN_STRING_TIDY: usize = 0x1_4000_6d70;
/// `EscadraName_AssignFromCStr(dst, cstr)` (`0x140015390`): initializes an
/// **uninitialized** 0x20-byte `EscadraString` slot (`len=0, cap=0xf`) and copies `cstr`.
const FN_STRING_INIT_FROM_CSTR: usize = 0x1_4001_5390;
/// `VectorString_MovePushBack(vec, str)` (`0x1400b8d30`): moves `str` into a
/// game-owned `CVec<EscadraString>`, growing via the game's allocator.
const FN_VEC_STRING_MOVE_PUSH: usize = 0x1_400b_8d30;
/// `VectorString_Clear(vec)` (`0x14015cd20`): destroys all elements in a
/// game-owned `CVec<EscadraString>` and sets `end = begin`.
const FN_VEC_STRING_CLEAR: usize = 0x1_4015_cd20;
/// `VectorString_Destroy(vec)` (`0x14005e580`): destroys all elements and frees
/// the backing buffer of a game-owned `CVec<EscadraString>`.
const FN_VEC_STRING_DESTROY: usize = 0x1_4005_e580;
/// `New(size)` (`0x140334094`): game CRT heap allocator.
const FN_CRT_NEW: usize = 0x1_4033_4094;
/// `Node::Node(this)` (`0x14027f200`): constructs a `0x128`-byte `Node`.
const FN_NODE_CTOR: usize = 0x1_4027_f200;
/// `Ship_LoadSeriaAndMarkPrize(path)` (`0x1401b08a0`): loads a `.seria` design
/// and appends it to `LIB_SHIPS` (`0x143a13a70`).
const FN_SHIP_LOAD_SERIA_AND_MARK_PRIZE: usize = 0x1_401b_08a0;
/// `Ship_CloneDesignAndInit(name, alignment, fuel_fraction, prize)` returns an owned native Node
/// for the caller, or null (1.163, 0x140209b00).
pub const FN_CLONE_SHIP_DESIGN_AND_INIT: usize = 0x1_4020_9b00;
pub type CloneShipDesignAndInitFn = unsafe extern "C" fn(*const c_char, f32, f32, u8) -> usize;
/// `Node::name` `EscadraString` offset (`0xc8`).
const NODE_NAME_OFFSET: usize = 0xc8;
/// `GetPropertyLinkedObject(prop)` (`0x14021b070`): resolves an `Escadra` child
/// property node to its linked ship `Creature*`.
const FN_GET_PROPERTY_LINKED_OBJECT: usize = 0x1_4021_b070;
/// `Get_Profile_()` (`0x140292a90`): returns the active `Profile*`.
const FN_GET_PROFILE: usize = 0x1_4029_2a90;
/// `Profile_FindCreatureByName(profile, name)` (`0x140292ce0`): searches
/// `Profile::locations` (`+0x210`) by `EscadraString` name.
const FN_FIND_LOCATION_BY_NAME: usize = 0x1_4029_2ce0;
/// `validateFloatArray_(a, b)` (`0x14020f9a0`): returns Euclidean `SQRTSS`
/// distance between two `Vec2` points (`0x14020fb47`).
const FN_VEC2_DISTANCE: usize = 0x1_4020_f9a0;
/// `Fleet_CreateEscadraFromShips` (`0x1401c7060`).
const FN_CREATE_ESCADRA_FROM_SHIPS: usize = 0x1_401c_7060;
/// `HGE::RandFloat(this, min, max)` (`0x1401742d0`, vtable `+0x110`).
const FN_HGE_RAND_FLOAT: usize = 0x1_4017_42d0;
/// `HGE::RandInt(this, min, max)` (`0x140174320`, vtable `+0x108`, inclusive).
const FN_HGE_RAND_INT: usize = 0x1_4017_4320;

/// Raw 0x20-byte stack scratch buffer matching `EscadraString` without Rust `Drop`.
#[repr(C, align(8))]
pub struct RawEscadraString {
    bytes: [u8; size_of::<EscadraString>()],
}

/// Raw 0x18-byte stack scratch header matching `CVec<EscadraString>` without Rust `Drop`.
#[repr(C, align(8))]
pub struct RawStringVec {
    pub begin: usize,
    pub end: usize,
    pub capacity_end: usize,
}

impl RawStringVec {
    pub const fn zeroed() -> Self {
        Self {
            begin: 0,
            end: 0,
            capacity_end: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

/// Fuel & speed telemetry read from a `LIB_SHIPS` design `Creature`, matching
/// `spawnTradeConvoy?` (`0x1402087de..0x14020918d`).
#[derive(Clone, Copy, Debug)]
pub struct DesignConvoyStats {
    /// `m_tele_airspeed` (`+0x1614`, `f32`).
    pub airspeed: f32,
    /// `m_tele_fuel_total` (`+0x1638`, `f64` -> `f32`, used for candidate check).
    pub fuel_total: f32,
    /// `m_tele_fuel_capacity` (`+0x1640`, `f64` -> `f32`, stored into convoy record).
    pub fuel_capacity: f32,
    /// `m_tele_fuel_need_cr` (`+0x1650`, `f64` -> `f32`).
    pub fuel_rate: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct DesignShipworksStats {
    pub combat_value: f32,
    pub has_planes: bool,
}

type CopyStringFn =
    unsafe extern "C" fn(*mut RawEscadraString, *const c_char, usize) -> *mut RawEscadraString;
type StringTidyFn = unsafe extern "C" fn(*mut RawEscadraString);
type StringInitFromCStrFn =
    unsafe extern "C" fn(*mut RawEscadraString, *const c_char) -> *mut RawEscadraString;
type VecStringMovePushFn = unsafe extern "C" fn(*mut RawStringVec, *mut RawEscadraString);
type VecStringClearFn = unsafe extern "C" fn(*mut RawStringVec);
type VecStringDestroyFn = unsafe extern "C" fn(*mut RawStringVec);
type CrtNewFn = unsafe extern "C" fn(usize) -> usize;
type NodeCtorFn = unsafe extern "C" fn(usize) -> usize;
type NodeDtorFn = unsafe extern "C" fn(usize, i32);
type ShipLoadSeriaFn = unsafe extern "C" fn(*const c_char);
type NodeFindChildByNameFn = unsafe extern "C" fn(usize, *const c_char) -> usize;
type GetPropertyLinkedObjectFn = unsafe extern "C" fn(usize) -> usize;
type GetProfileFn = unsafe extern "C" fn() -> usize;
type FindLocationByNameFn = unsafe extern "C" fn(usize, *const RawEscadraString) -> usize;
type Vec2DistanceFn = unsafe extern "C" fn(*const Vec2, *const Vec2) -> f32;
type CreateEscadraFromShipsFn =
    unsafe extern "C" fn(*mut RawStringVec, f32, i32, *const Vec2, *const c_char, i32) -> usize;
type HgeRandFloatFn = unsafe extern "C" fn(usize, f32, f32) -> f32;
type HgeRandIntFn = unsafe extern "C" fn(usize, i32, i32) -> i32;

/// Page-checked unaligned scalar read from game memory.
pub unsafe fn read_checked<T: Copy>(address: usize) -> Option<T> {
    let end = address.checked_add(size_of::<T>())?;
    if address < 0x1_0000 {
        return None;
    }
    if !is_readable_page(address) {
        return None;
    }
    if (end - 1) / 4096 != address / 4096 && !is_readable_page(end - 1) {
        return None;
    }
    // SAFETY: `VirtualQuery` confirmed all spanned pages are committed and readable;
    // `read_unaligned` avoids alignment assumptions on raw game addresses.
    Some((address as *const T).read_unaligned())
}

unsafe fn is_readable_page(address: usize) -> bool {
    let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
    if VirtualQuery(
        address as *const c_void,
        &mut info,
        size_of::<MEMORY_BASIC_INFORMATION>(),
    ) == 0
    {
        return false;
    }
    info.State == 0x1000 && info.Protect & 0x101 == 0 && info.Protect != 0
}

/// Assigns `text` into an **existing, initialized** game-owned `EscadraString` at `dst`
/// (e.g. `NPC.m_ship_first`, which was constructed by `NPC_ConstructRecord`).
pub unsafe fn assign_existing_escadra_string(dst: *mut RawEscadraString, text: &str) {
    if dst.is_null() {
        return;
    }
    // SAFETY: `FN_COPY_STRING` (`0x1400056e0`) takes `(dst, ptr, count)` on an
    // already-constructed `EscadraString` and copies `count` bytes via the game CRT.
    let copy_fn: CopyStringFn = std::mem::transmute(FN_COPY_STRING);
    copy_fn(dst, text.as_ptr().cast::<c_char>(), text.len());
}

/// Initializes an **uninitialized** out-parameter `EscadraString` (`sret` ABI, such as
/// `endgameTarkhanShipNames?` at `0x140238e70` where the caller passes raw stack space
/// `[RBP + 0xa00]` with garbage `[dst + 0x18]`) and returns `dst` in `RAX`.
pub unsafe fn init_uninitialized_escadra_string_cstr(
    dst: *mut RawEscadraString,
    cstr: *const c_char,
) -> *mut RawEscadraString {
    if dst.is_null() {
        return dst;
    }
    let safe_cstr = if cstr.is_null() { c"".as_ptr() } else { cstr };
    // SAFETY: `FN_STRING_INIT_FROM_CSTR` (`0x140015390`) writes `[dst+0x10]=0`,
    // `[dst+0x18]=0xf`, `[dst]=0` BEFORE calling `CopyString`, matching the exact
    // C++ return-value construction contract at `0x140239992` / `0x1402399c3`.
    let init_fn: StringInitFromCStrFn = std::mem::transmute(FN_STRING_INIT_FROM_CSTR);
    init_fn(dst, safe_cstr)
}

/// Clears a game-owned `CVec<EscadraString>` (`end = begin` after tidying elements).
pub unsafe fn clear_game_string_vec(vec: *mut RawStringVec) {
    if vec.is_null() {
        return;
    }
    // SAFETY: `FN_VEC_STRING_CLEAR` (`0x14015cd20`) destroys initialized strings
    // in `[begin, end)` using the game's CRT allocator and sets `end = begin`.
    let clear_fn: VecStringClearFn = std::mem::transmute(FN_VEC_STRING_CLEAR);
    clear_fn(vec);
}

/// Counts the initialized elements of a borrowed native string vector.
///
/// # Safety
/// `vec` must be a non-null, aligned, initialized header valid on the game
/// thread; it and its backing storage must not change during this call.
pub unsafe fn game_string_vec_len(vec: *const RawStringVec) -> usize {
    (*vec).end.saturating_sub((*vec).begin) / size_of::<RawEscadraString>()
}

/// Discards only the tail, leaving the surviving native strings in place.
///
/// # Safety
/// `vec` must be a non-null, aligned, initialized native vector with live,
/// properly aligned elements. The game-thread caller exclusively lends it for
/// this operation and remains responsible for destroying the remaining buffer.
pub unsafe fn truncate_game_string_vec(vec: *mut RawStringVec, keep: usize) {
    let len = game_string_vec_len(vec);
    if keep >= len {
        return;
    }
    let stride = size_of::<RawEscadraString>();
    let new_end = (*vec).begin + keep * stride;
    // SAFETY: The native tidy routine destroys each initialized trailing string
    // with the correct CRT, just as the native clear routine does for the full range.
    let tidy: StringTidyFn = std::mem::transmute(FN_STRING_TIDY);
    while (*vec).end > new_end {
        (*vec).end -= stride;
        tidy((*vec).end as *mut RawEscadraString);
    }
}

/// Destroys and frees a game-owned `CVec<EscadraString>`.
pub unsafe fn destroy_game_string_vec(vec: *mut RawStringVec) {
    if vec.is_null() {
        return;
    }
    // SAFETY: `FN_VEC_STRING_DESTROY` (`0x14005e580`) frees all elements and the
    // vector's backing allocation via the game's CRT `free`.
    let destroy_fn: VecStringDestroyFn = std::mem::transmute(FN_VEC_STRING_DESTROY);
    destroy_fn(vec);
}

/// Appends a ship name to a game-owned `CVec<EscadraString>` using native CRT routines.
pub unsafe fn push_game_string(vec: *mut RawStringVec, name_cstr: *const c_char) {
    if vec.is_null() || name_cstr.is_null() {
        return;
    }
    let mut temp = RawEscadraString { bytes: [0; 0x20] };
    // SAFETY: `temp` is a valid 0x20-byte stack buffer; `FN_STRING_INIT_FROM_CSTR`
    // initializes it, `FN_VEC_STRING_MOVE_PUSH` moves it into `vec`, and
    // `FN_STRING_TIDY` cleans up any remaining heap state.
    let init_fn: StringInitFromCStrFn = std::mem::transmute(FN_STRING_INIT_FROM_CSTR);
    let push_fn: VecStringMovePushFn = std::mem::transmute(FN_VEC_STRING_MOVE_PUSH);
    let tidy_fn: StringTidyFn = std::mem::transmute(FN_STRING_TIDY);
    init_fn(&mut temp, name_cstr);
    push_fn(vec, &mut temp);
    tidy_fn(&mut temp);
}

struct CachedDesign {
    container_node: usize,
    mtime: Option<SystemTime>,
}

struct CustomShipCache {
    ship_dirs: Vec<String>,
    loaded: HashMap<String, CachedDesign>,
    missing_logged: std::collections::HashSet<String>,
}

static CUSTOM_SHIP_CACHE: OnceLock<Mutex<CustomShipCache>> = OnceLock::new();

fn cache_lock() -> std::sync::MutexGuard<'static, CustomShipCache> {
    CUSTOM_SHIP_CACHE
        .get_or_init(|| {
            Mutex::new(CustomShipCache {
                ship_dirs: vec!["Modloader/ships".to_string(), "Ships".to_string()],
                loaded: HashMap::new(),
                missing_logged: std::collections::HashSet::new(),
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Configures the ordered list of directories searched for custom `.seria`
/// ship designs not present in vanilla `Objects/Designs/`.
pub fn init_custom_ship_dirs(dirs: Vec<String>) {
    let mut cache = cache_lock();
    cache.ship_dirs = dirs;
}

struct LibShipsSwapGuard {
    previous: usize,
}

impl Drop for LibShipsSwapGuard {
    fn drop(&mut self) {
        // SAFETY: `LIB_SHIPS_GLOBAL` (`0x143a13a70`) is the game's writable pointer
        // global; restoring `self.previous` returns it to its original `LIB_SHIPS`.
        unsafe {
            *(LIB_SHIPS_GLOBAL as *mut usize) = self.previous;
        }
    }
}

unsafe fn find_child_by_name(parent_node: usize, name_cstr: *const c_char) -> usize {
    if parent_node == 0 || name_cstr.is_null() {
        return 0;
    }
    let Some(vtbl) = read_checked::<usize>(parent_node) else {
        return 0;
    };
    let Some(find_fn_addr) = read_checked::<usize>(vtbl + NODE_VTBL_FIND_CHILD_BY_NAME) else {
        return 0;
    };
    if find_fn_addr == 0 {
        return 0;
    }
    // SAFETY: `parent_node` is a live `Node*`; vtable `+0xb8` is `Node::FindChildByName`.
    let find_fn: NodeFindChildByNameFn = std::mem::transmute(find_fn_addr);
    find_fn(parent_node, name_cstr)
}

unsafe fn create_private_ship_container() -> Option<usize> {
    let crt_new: CrtNewFn = std::mem::transmute(FN_CRT_NEW);
    let node_ctor: NodeCtorFn = std::mem::transmute(FN_NODE_CTOR);
    let copy_str: CopyStringFn = std::mem::transmute(FN_COPY_STRING);
    let raw = crt_new(0x128);
    if raw == 0 {
        return None;
    }
    let node = node_ctor(raw);
    if node == 0 {
        return None;
    }
    copy_str(
        (node + NODE_NAME_OFFSET) as *mut RawEscadraString,
        c"HEE_SHIP".as_ptr(),
        8,
    );
    Some(node)
}

unsafe fn destroy_private_ship_container(container_node: usize) {
    if container_node == 0 {
        return;
    }
    if let Some(vtbl) = read_checked::<usize>(container_node) {
        if let Some(dtor_addr) = read_checked::<usize>(vtbl) {
            if dtor_addr != 0 {
                // SAFETY: `dtor_addr` is `Node::~Node(this, deleting=1)` at vtable `+0x00`.
                let dtor: NodeDtorFn = std::mem::transmute(dtor_addr);
                dtor(container_node, 1);
            }
        }
    }
}

fn find_seria_in_dirs(dirs: &[String], name: &str) -> Option<(PathBuf, Option<SystemTime>)> {
    for dir in dirs {
        let candidate = PathBuf::from(dir).join(format!("{name}.seria"));
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() {
                return Some((candidate, meta.modified().ok()));
            }
        }
    }
    None
}

unsafe fn load_design_into_private_container(
    path_str: &str,
    expected_name_cstr: *const c_char,
    expected_name: &str,
) -> Option<usize> {
    let path_cstr = CString::new(path_str).ok()?;
    let container = create_private_ship_container()?;

    let prev_lib = *(LIB_SHIPS_GLOBAL as *const usize);
    *(LIB_SHIPS_GLOBAL as *mut usize) = container;
    let _guard = LibShipsSwapGuard { previous: prev_lib };

    // SAFETY: `Ship_LoadSeriaAndMarkPrize` (`0x1401b08a0`) loads the `.seria` file
    // and appends it to `[LIB_SHIPS_GLOBAL]`, which `_guard` restores on drop.
    let load_fn: ShipLoadSeriaFn = std::mem::transmute(FN_SHIP_LOAD_SERIA_AND_MARK_PRIZE);
    load_fn(path_cstr.as_ptr());
    drop(_guard);

    let children_count = read_checked::<usize>(container + NODE_CHILDREN_OFFSET + 8).unwrap_or(0);
    if children_count == 0 {
        destroy_private_ship_container(container);
        return None;
    }

    // If the file was renamed on disk so internal `m_name` differs from filename stem,
    // sync the loaded child's `Node::name` so `FindChildByName` matches it.
    if find_child_by_name(container, expected_name_cstr) == 0 {
        if let Some(head) = read_checked::<usize>(container + NODE_CHILDREN_OFFSET) {
            if let Some(first_dll) = read_checked::<usize>(head) {
                if let Some(child_node) = read_checked::<usize>(first_dll + 0x10) {
                    if child_node != 0 {
                        let copy_str: CopyStringFn = std::mem::transmute(FN_COPY_STRING);
                        copy_str(
                            (child_node + NODE_NAME_OFFSET) as *mut RawEscadraString,
                            expected_name_cstr,
                            expected_name.len(),
                        );
                    }
                }
            }
        }
    }

    Some(container)
}

/// Ensures `name_cstr` is available either in vanilla `LIB_SHIPS` (`0x143a13a70`)
/// or in HEE's private `CustomShipCache` (loaded from `ship_dirs` without
/// touching `LIB_SHIPS`, so Shipworks never hides/locks `Ships/` designs).
///
/// Returns `Some(private_container)` when resolved from `ship_dirs`, or `None`
/// when `LIB_SHIPS` already has it (or the design was not found).
pub unsafe fn ensure_custom_design_container(name_cstr: *const c_char) -> Option<usize> {
    if name_cstr.is_null() {
        return None;
    }
    let lib_ships = read_checked::<usize>(LIB_SHIPS_GLOBAL).unwrap_or(0);
    if lib_ships != 0 && find_child_by_name(lib_ships, name_cstr) != 0 {
        return None;
    }
    let Ok(name) = CStr::from_ptr(name_cstr).to_str() else {
        return None;
    };
    if name.is_empty() {
        return None;
    }

    let mut cache = cache_lock();
    let found = find_seria_in_dirs(&cache.ship_dirs, name);
    let Some((path, mtime)) = found else {
        if cache.missing_logged.insert(name.to_string()) {
            log::warn!(
                "hf_hee: ship design {name:?} not found in Objects/Designs/ or {:?}",
                cache.ship_dirs
            );
        }
        return None;
    };

    if let Some(entry) = cache.loaded.get(name) {
        if entry.mtime == mtime {
            return Some(entry.container_node);
        }
        let old_container = entry.container_node;
        destroy_private_ship_container(old_container);
        cache.loaded.remove(name);
        log::info!(
            "hf_hee: reloading modified design {name:?} from {}",
            path.display()
        );
    } else {
        log::info!(
            "hf_hee: loaded custom design {name:?} from {}",
            path.display()
        );
    }

    let path_str = path.to_string_lossy().replace('\\', "/");
    let container = load_design_into_private_container(&path_str, name_cstr, name)?;
    cache.loaded.insert(
        name.to_string(),
        CachedDesign {
            container_node: container,
            mtime,
        },
    );
    Some(container)
}

/// Callback used by the `renderShipPhoto__` and `Ship_CloneDesignAndInit`
/// detours: returns `LIB_SHIPS` when it has `name_cstr`, else HEE's private
/// container for that custom design (or `LIB_SHIPS` on miss).
pub unsafe extern "C" fn resolve_ship_library_for_name(name_cstr: *const c_char) -> usize {
    if let Some(container) = ensure_custom_design_container(name_cstr) {
        return container;
    }
    read_checked::<usize>(LIB_SHIPS_GLOBAL).unwrap_or(0)
}

/// Resolves `name_cstr` in `LIB_SHIPS` (`0x143a13a70`) or HEE's private custom
/// ship cache to its root `Creature*`, following `retCreature154c_` (`0x140219980..0x1402199c8`).
///
/// # Safety
/// Call on the game thread while the design library is live. A non-null
/// `name_cstr` must be readable through the terminator until return. The result
/// is borrowed game memory and must not be retained across cache reloads.
pub unsafe fn lookup_design_creature(name_cstr: *const c_char) -> Option<usize> {
    if name_cstr.is_null() {
        return None;
    }
    let lib_ships = read_checked::<usize>(LIB_SHIPS_GLOBAL).unwrap_or(0);
    let mut design_node = if lib_ships != 0 {
        find_child_by_name(lib_ships, name_cstr)
    } else {
        0
    };
    if design_node == 0 {
        if let Some(container) = ensure_custom_design_container(name_cstr) {
            design_node = find_child_by_name(container, name_cstr);
        }
    }
    if design_node == 0 {
        return None;
    }
    let children_count = read_checked::<usize>(design_node + NODE_CHILDREN_OFFSET + 8)?;
    if children_count == 0 {
        return None;
    }
    let children_head = read_checked::<usize>(design_node + NODE_CHILDREN_OFFSET)?;
    let first_dll_node = read_checked::<usize>(children_head)?;
    let first_child_body = read_checked::<usize>(first_dll_node + 0x10)?;
    if first_child_body == 0 {
        return None;
    }
    let creature = read_checked::<usize>(first_child_body + CHILD_DATA_OWNER_CREATURE_OFFSET)?;
    (creature != 0).then_some(creature)
}

/// Looks up `name_cstr` in `LIB_SHIPS` or HEE's custom cache and returns `design+0x15f8`.
///
/// # Safety
/// Same requirements as [`lookup_design_creature`]. Only a copied scalar escapes.
pub unsafe fn lookup_design_strength(name_cstr: *const c_char) -> f32 {
    let Some(creature) = lookup_design_creature(name_cstr) else {
        return 0.0;
    };
    read_checked::<f32>(creature + CREATURE_COMBAT_VALUE_OFFSET).unwrap_or(0.0)
}

/// Reads fuel/speed stats for `spawnTradeConvoy?` from a `LIB_SHIPS` design.
pub unsafe fn lookup_design_convoy_stats(name_cstr: *const c_char) -> Option<DesignConvoyStats> {
    let creature = lookup_design_creature(name_cstr)?;
    let airspeed = read_checked::<f32>(creature + CREATURE_AIRSPEED_OFFSET)?;
    let fuel_total = read_checked::<f64>(creature + CREATURE_FUEL_TOTAL_OFFSET)? as f32;
    let fuel_capacity = read_checked::<f64>(creature + CREATURE_FUEL_CAPACITY_OFFSET)? as f32;
    let fuel_rate = read_checked::<f64>(creature + CREATURE_FUEL_NEED_CR_OFFSET)? as f32;
    Some(DesignConvoyStats {
        airspeed,
        fuel_total,
        fuel_capacity,
        fuel_rate,
    })
}

/// Reads combat value and carrier capability for Shipworks `TEST` auto-classification.
pub unsafe fn lookup_design_shipworks_stats(
    name_cstr: *const c_char,
) -> Option<DesignShipworksStats> {
    let creature = lookup_design_creature(name_cstr)?;
    let combat_value = read_checked::<f32>(creature + CREATURE_COMBAT_VALUE_OFFSET).unwrap_or(0.0);
    let planes_begin = read_checked::<usize>(creature + CREATURE_PLANES_VEC_OFFSET).unwrap_or(0);
    let planes_end = read_checked::<usize>(creature + CREATURE_PLANES_VEC_OFFSET + 8).unwrap_or(0);
    let has_planes = planes_end > planes_begin;
    Some(DesignShipworksStats {
        combat_value,
        has_planes,
    })
}

/// Reads a bounded UTF-8 view of a game-owned `EscadraString` at `str_addr` without taking ownership.
unsafe fn read_escadra_string_lossy(str_addr: usize) -> Option<String> {
    let len = read_checked::<usize>(str_addr + 0x10)?;
    let cap = read_checked::<usize>(str_addr + 0x18)?;
    if len > 256 || len > cap {
        return None;
    }
    let buf_addr = if cap >= 0x10 {
        read_checked::<usize>(str_addr)?
    } else {
        str_addr
    };
    if buf_addr == 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(len);
    for i in 0..len {
        bytes.push(read_checked::<u8>(buf_addr + i)?);
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Marks the trade ship inside a newly created Trade Convoy `Escadra` with
/// `m_prize = 1` (`+0xc19`) and `m_playable = 0` (`+0xad0`), replicating
/// `Ship_LoadSeriaAndMarkPrize` (`0x1401b0a1d..0x1401b0a24`) for custom trader designs!
pub unsafe fn mark_first_matching_ship_as_prize(escadra: usize, trader_name: &str) {
    if escadra == 0 || trader_name.is_empty() {
        return;
    }
    let Some(head) = read_checked::<usize>(escadra + ESCADRA_CHILDREN_HEAD_OFFSET) else {
        return;
    };
    if head == 0 {
        return;
    }
    let get_linked: GetPropertyLinkedObjectFn = std::mem::transmute(FN_GET_PROPERTY_LINKED_OBJECT);
    let mut cur = read_checked::<usize>(head).unwrap_or(0);
    let mut steps = 0usize;
    while cur != 0 && cur != head && steps < 64 {
        steps += 1;
        if let Some(prop) = read_checked::<usize>(cur + 0x10) {
            if prop != 0 {
                // SAFETY: `prop` is a live `Property*` child node of `escadra`.
                let ship = get_linked(prop);
                if ship != 0 {
                    let matches = read_escadra_string_lossy(ship + CREATURE_SHIP_NAME_OFFSET)
                        .is_some_and(|s| s == trader_name);
                    if matches {
                        // SAFETY: `ship` is the freshly cloned `Creature*` in `escadra`;
                        // `+0xc19` (`m_prize`) and `+0xad0` (`m_playable`) are single-byte flags.
                        *((ship + CREATURE_PRIZE_OFFSET) as *mut u8) = 1;
                        *((ship + CREATURE_PLAYABLE_OFFSET) as *mut u8) = 0;
                        return;
                    }
                }
            }
        }
        cur = read_checked::<usize>(cur).unwrap_or(0);
    }
}

/// Reads `Profile::hardmode != 0` from the active profile (`0x140292a90`).
pub unsafe fn is_hard_mode() -> bool {
    // SAFETY: `FN_GET_PROFILE` returns the active `Profile*` (or 0 if uninitialized).
    let get_profile: GetProfileFn = std::mem::transmute(FN_GET_PROFILE);
    let profile = get_profile();
    if profile == 0 {
        return false;
    }
    read_checked::<u8>(profile + PROFILE_HARDMODE_OFFSET).unwrap_or(0) != 0
}

/// Reads `Profile::endwar != 0` (`+0x2e9`, true once Khiva defense / Nuclear War begins).
pub unsafe fn is_endwar() -> bool {
    // SAFETY: `FN_GET_PROFILE` returns the active `Profile*` (or 0 if uninitialized).
    let get_profile: GetProfileFn = std::mem::transmute(FN_GET_PROFILE);
    let profile = get_profile();
    if profile == 0 {
        return false;
    }
    read_checked::<u8>(profile + PROFILE_ENDWAR_OFFSET).unwrap_or(0) != 0
}

/// Replicates `Endgame_BuildEscadra`'s `"UR"` distance gate (`0x140207828..0x1402078e8`):
/// `true` on Hard mode, or when `"UR"` is missing, or when `dist("UR", pos) >= 5000.0`.
pub unsafe fn is_far_from_ur_or_hard(spawn_pos: *const Vec2) -> bool {
    if is_hard_mode() || spawn_pos.is_null() {
        return true;
    }
    let get_profile: GetProfileFn = std::mem::transmute(FN_GET_PROFILE);
    let profile = get_profile();
    if profile == 0 {
        return true;
    }

    let mut ur_name = RawEscadraString { bytes: [0; 0x20] };
    let init_fn: StringInitFromCStrFn = std::mem::transmute(FN_STRING_INIT_FROM_CSTR);
    let find_fn: FindLocationByNameFn = std::mem::transmute(FN_FIND_LOCATION_BY_NAME);
    let tidy_fn: StringTidyFn = std::mem::transmute(FN_STRING_TIDY);
    let dist_fn: Vec2DistanceFn = std::mem::transmute(FN_VEC2_DISTANCE);

    init_fn(&mut ur_name, c"UR".as_ptr());
    let ur_loc = find_fn(profile, &ur_name);
    tidy_fn(&mut ur_name);

    if ur_loc == 0 {
        return true;
    }
    let ur_pos = (ur_loc + LOCATION_POS_OFFSET) as *const Vec2;
    dist_fn(ur_pos, spawn_pos) >= 5000.0
}

/// Calls `Fleet_CreateEscadraFromShips` (`0x1401c7060`).
pub unsafe fn create_escadra_from_ships(
    names: *mut RawStringVec,
    variant: f32,
    role: i32,
    pos: *const Vec2,
    escadra_name: *const c_char,
    field_1a20: i32,
) -> usize {
    // SAFETY: Forwards exact native arguments to `0x1401c7060`.
    let create_fn: CreateEscadraFromShipsFn = std::mem::transmute(FN_CREATE_ESCADRA_FROM_SHIPS);
    create_fn(names, variant, role, pos, escadra_name, field_1a20)
}

/// Calls `HGE::RandFloat(min, max)` (`0x1401742d0`).
pub unsafe fn hge_rand_float(min: f32, max: f32) -> f32 {
    let hge = read_checked::<usize>(HGE_GLOBAL).unwrap_or(0);
    // SAFETY: `0x1401742d0` steps the global LCG at `0x1439e8688` (ignoring `this` in `RCX`).
    let rand_fn: HgeRandFloatFn = std::mem::transmute(FN_HGE_RAND_FLOAT);
    rand_fn(hge, min, max)
}

/// Calls `HGE::RandInt(min, max)` (`0x140174320`, inclusive `[min, max]`).
pub unsafe fn hge_rand_int(min: i32, max: i32) -> i32 {
    if max <= min {
        return min;
    }
    let hge = read_checked::<usize>(HGE_GLOBAL).unwrap_or(0);
    // SAFETY: `0x140174320` steps the global LCG and requires `max - min + 1 != 0`
    // (`DIV R8D`); `max > min` guarantees `R8D >= 2`.
    let rand_fn: HgeRandIntFn = std::mem::transmute(FN_HGE_RAND_INT);
    rand_fn(hge, min, max)
}
