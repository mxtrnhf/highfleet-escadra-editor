//! Native detours for all 8 HighFleet 1.163 ship-pool sites.
//!
//! Each detour is installed **only** when its corresponding `escadra.json`
//! section has edits, after verifying the exact 1.163 instruction bytes at the
//! hook site. Every FFI callback catches panics (`catch_unwind`) so Rust never
//! unwinds across a native frame.
//!
//! Hook ownership & byte proofs:
//! 1. `0x140203b80` (`somethingSpawnShips` entry, 7B): garrisons (pool 0,
//!    campaign vs endgame), mercenary cities (pool 2), endgame free ships
//!    (pool 4), and Tactical Air/Missile packages (`chanceA` / `chanceB`).
//! 2. `0x1402077c0` (`Endgame_BuildEscadra` entry, 7B): roaming & endgame
//!    Strike Groups (`role = 5`).
//! 3. `0x140262a19` (`spawnEndgameShips?` phase-3 rider, 15B → `0x140262a28`):
//!    outer endgame Strike Group missile-carrier rider.
//! 4. `0x14028f695` (`restOfEventsPrologueAntIsaiah` Tarkhan switch, 7B →
//!    `0x14028f783`): named Tarkhan personal ships (`NPC.m_ship_first`).
//!    **Bugfix (v0.3.0):** `patchy-rs` `preserved_call` only saves `XMM0..XMM5`
//!    while Win64 ABI treats `XMM6..XMM15` as callee-saved (`restOfEventsPrologueAntIsaiah`
//!    holds `0.0f` in `XMM15`, `1500.0f` in `XMM6`, abs-mask in `XMM7` across the
//!    loop!). Calling `detour_assign_campaign_tarkhan_ship` as a normal Rust
//!    `extern "C"` function guarantees the Rust compiler saves/restores every
//!    `XMM6..XMM15` register it touches, preventing `XMM` loop-invariant corruption!
//! 5. `0x140238e70` (`endgameTarkhanShipNames?` entry, 5B): Khiva finale
//!    Tarkhan flagship groups `1..4` (`sret` ABI: initializes raw `[RCX]` via
//!    `0x140015390` and returns `RCX` in `RAX`).
//! 6. `0x14021b96f` (`addReinforceingShips` tier dispatch, 8B → `0x14021bd59`):
//!    Tarkhan call-in reinforcement ships (`tier 0` and `tier 1`).
//! 7. `0x140208660` (`spawnTradeConvoy?` entry, 7B): prize trade ships +
//!    fuel-endurance convoy escorts (`role = 1`).
//! 8. `0x140206950` (`Fleet_BuildShopOffer` entry, 7B): Shipworks `TEST`
//!    combat opponent selector (`SMALL` / `MID` / `LARGE` / `CARRIER`).
//!
//! Group-count hooks (installed only when the matching `count` field is set):
//! 9. `0x14028fd63` (5B, `MOV EDX, 0x1e`): Trade Convoy count argument
//!    (`traders.count`, vanilla 30 convoys at campaign start).
//! 10. `0x14028fd4d` (5B, `CMP ESI, 0x6; JGE`): campaign roaming Strike Group
//!     loop bound (`strikegroups.count`, vanilla 6), plus `0x14028fb4a` (8B)
//!     entry skip when `count <= 0` because the campaign loop is `do ... while`.
//! 11. `0x1402623de` (9B, `CMP RBX, RSI; JZ`): endgame Khiva assault SG wave —
//!     clamps the walked vector's end `RSI` to `min(RSI, begin + 8*count)`.
//! 12. `0x1402626b9` (9B, `CMP ESI, 0x3; JGE`) & `0x1402629b1` (9B, `CMP EAX, 0x3; JL`):
//!     endgame outer Nuclear War SG wave top-of-loop and bottom-of-loop bounds (vanilla 3).
//! `tactical_air.count` / `tactical_missile.count` are not separate hook sites:
//! they adjust the `chanceA` / `chanceB` arguments inside the `somethingSpawnShips`
//! detour (pool `0` garrisons only).
//! 13. `0x14028fc27` (9B, `TEST RBX, RBX; JZ`): campaign SG city pick
//!    (`strikegroups.sprinkle`) — replaces the first-eligible `Location*` in `RBX`
//!    with a uniformly random eligible city (same `+0x2e8 >= 2` / `+0x248 != 0`
//!    filters as the vanilla scan), so high `count` values spread across the map.

use std::ffi::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::OnceLock;

use patchy::{Condition, PatchSession, ProcessModule, ReturnType, Trampoline};

use crate::config::{ShipCount, MAX_COMBAT_BUDGET};
use crate::native::{
    assign_existing_escadra_string, clear_game_string_vec, create_escadra_from_ships,
    destroy_game_string_vec, game_string_vec_len, get_profile, ground_defense_city_key,
    ground_defense_weapon_snapshot, hge_rand_float, hge_rand_int, init_custom_ship_dirs,
    init_uninitialized_escadra_string_cstr, is_endwar, is_far_from_ur_or_hard, is_hard_mode,
    lookup_design_convoy_stats, lookup_design_creature, lookup_design_shipworks_stats,
    lookup_design_strength, mark_first_matching_ship_as_prize, native_ground_fire_range,
    native_small_caliber_range, prepare_ground_defense_ai, push_game_string, read_checked,
    resolve_ship_library_for_name, seat_ground_defense, truncate_game_string_vec,
    CloneShipDesignAndInitFn, RawEscadraString, RawStringVec, Vec2, CREATURE_GROUND_MODE_OFFSET,
    FN_CLONE_SHIP_DESIGN_AND_INIT, LOCATION_FLAG_OFFSET, LOCATION_KIND_STATE_OFFSET,
    NPC_SHIP_FIRST_OFFSET, PROFILE_LOCATIONS_OFFSET, SCENARIO_GROUND_DEFENSE_MODE,
};
use crate::pool_math::{
    classify_shipworks_bucket, convoy_can_support_escort, roll_spawn_ships_indices,
    roll_strikegroup_indices, ExtraEscortPool, PoolEntry, ResolvedPools, ShipworksBucket,
};
use crate::pools::{GARRISON_POOL_ID, MERC_CITIES_CAMPAIGN_POOL_ID, MERC_CITIES_ENDGAME_POOL_ID};

static RESOLVED_POOLS: OnceLock<ResolvedPools> = OnceLock::new();
static LOGGED_HOOK_PANIC: AtomicBool = AtomicBool::new(false);

const SPAWN_SHIPS_RVA: usize = 0x203b80;
const SPAWN_SHIPS_STOLEN: usize = 7;
const SPAWN_SHIPS_GUARD: [u8; 16] = [
    0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x10, 0x48, 0x89, 0x70, 0x18, 0x48, 0x89, 0x78, 0x20, 0x55,
];

const STRIKEGROUPS_RVA: usize = 0x2077c0;
const STRIKEGROUPS_STOLEN: usize = 7;
const STRIKEGROUPS_GUARD: [u8; 16] = [
    0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x08, 0x55, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56,
];

const SG_RIDER_RVA: usize = 0x262a19;
const SG_RIDER_RESUME_RVA: usize = 0x262a28;
const SG_RIDER_STOLEN: usize = 15;
const SG_RIDER_GUARD: [u8; 15] = [
    0x48, 0x8d, 0x0d, 0x40, 0xae, 0x10, 0x00, 0x66, 0x0f, 0x2f, 0xf1, 0x48, 0x0f, 0x47, 0xcf,
];

const STRIKEGROUP_ROLE: i32 = 5;

// Native roster splice sites in Steam 1.163; see the pool audit in `pools.rs`.
const NATIVE_TACTICAL_PACKAGES_RVA: usize = 0x205906;
const NATIVE_TACTICAL_CLEANUP_RVA: usize = 0x205a4d;
const NATIVE_STRIKEGROUP_ROSTER_READY_RVA: usize = 0x2085c7;
const NATIVE_HIRE_ROSTER_READY_RVA: usize = 0x2a8347;
const NATIVE_HIRE_OFFER_CAP: usize = 5;

const TARKHAN_SWITCH_RVA: usize = 0x28f695;
const TARKHAN_SWITCH_RESUME_RVA: usize = 0x28f783;
const TARKHAN_SWITCH_STOLEN: usize = 7;
const TARKHAN_SWITCH_GUARD: [u8; 25] = [
    0x48, 0x8b, 0x0d, 0x44, 0x23, 0x78, 0x03, 0x48, 0x8b, 0x01, 0xba, 0x01, 0x00, 0x00, 0x00, 0x44,
    0x8d, 0x42, 0x0a, 0xff, 0x90, 0x08, 0x01, 0x00, 0x00,
];

const TARKHAN_KHIVA_RVA: usize = 0x238e70;
const TARKHAN_KHIVA_STOLEN: usize = 5;
const TARKHAN_KHIVA_GUARD: [u8; 16] = [
    0x48, 0x89, 0x5c, 0x24, 0x10, 0x48, 0x89, 0x74, 0x24, 0x18, 0x48, 0x89, 0x7c, 0x24, 0x20, 0x55,
];

const REINFORCE_TIER_RVA: usize = 0x21b96f;
const REINFORCE_TIER_RESUME_RVA: usize = 0x21bd59;
const REINFORCE_TIER_STOLEN: usize = 8;
const REINFORCE_TIER_GUARD: [u8; 16] = [
    0x85, 0xdb, 0x0f, 0x84, 0x80, 0x08, 0x00, 0x00, 0x83, 0xeb, 0x01, 0x0f, 0x84, 0x50, 0x02, 0x00,
];

const TRADE_CONVOY_RVA: usize = 0x208660;
const TRADE_CONVOY_STOLEN: usize = 7;
const TRADE_CONVOY_GUARD: [u8; 16] = [
    0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x08, 0x55, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56,
];

const SHIPWORKS_TEST_RVA: usize = 0x206950;
const SHIPWORKS_TEST_STOLEN: usize = 7;
const SHIPWORKS_TEST_GUARD: [u8; 16] = [
    0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x10, 0x48, 0x89, 0x70, 0x18, 0x48, 0x89, 0x78, 0x20, 0x55,
];

// --- Group-count hook sites (loop bounds / count argument, verified bytes) ---

/// Trade Convoy count argument: `MOV EDX, 0x1e` (vanilla 30) at `0x28fd63` in
/// `restOfEventsPrologueAntIsaiah`, right before `CALL 0x14028fec0` (the convoy
/// spawn loop; sole caller of that function).
const TRADER_COUNT_RVA: usize = 0x28fd63;
const TRADER_COUNT_STOLEN: usize = 5;
const TRADER_COUNT_GUARD: [u8; 5] = [0xba, 0x1e, 0x00, 0x00, 0x00];
const TRADER_COUNT_RESUME_RVA: usize = 0x28fd68;

/// Campaign roaming Strike Group loop entry (`MOVSS XMM0, [0x1403c0e24]` at
/// `0x28fb4a`, right after `rep_14026abe0_New`). Used when `count <= 0` to skip
/// the `do ... while` loop completely (`0x28fd4d` is bottom-tested).
const SG_COUNT_CAMPAIGN_ENTRY_RVA: usize = 0x28fb4a;
const SG_COUNT_CAMPAIGN_ENTRY_STOLEN: usize = 8;
const SG_COUNT_CAMPAIGN_ENTRY_GUARD: [u8; 8] = [0xf3, 0x0f, 0x10, 0x05, 0xd2, 0x12, 0x13, 0x00];

/// Campaign roaming Strike Group loop bound: `CMP ESI, 0x6; JGE` at `0x28fd4d`
/// (`INC ESI` at `0x28fd4b` stays; `JGE` exits to `0x28fd5f`, fall-through
/// continues at `0x28fd52`).
const SG_COUNT_CAMPAIGN_RVA: usize = 0x28fd4d;
const SG_COUNT_CAMPAIGN_STOLEN: usize = 5;
const SG_COUNT_CAMPAIGN_GUARD: [u8; 5] = [0x83, 0xfe, 0x06, 0x7d, 0x0d];
const SG_COUNT_CAMPAIGN_CONT_RVA: usize = 0x28fd52;
const SG_COUNT_CAMPAIGN_EXIT_RVA: usize = 0x28fd5f;

/// Endgame Khiva assault SG wave: vector-walk entry `CMP RBX, RSI; JZ 0x26333f`
/// at `0x2623de` in `spawnEndgameShips?` (`0x261a20`). `RBX` = vector begin
/// (`[RBP+0x28]`), `RSI` = end; the per-iteration check `CMP RDI, RSI` at
/// `0x2625d5` reads the clamped `RSI`. Clamping `RSI = min(RSI, RBX + 8*count)`
/// caps the wave at `count` spawns (and `count == 0` makes the entry `JZ` fire,
/// spawning none). `RSI` is reloaded on every path after the loop; `RAX` is
/// dead at this point.
const SG_COUNT_KHIVA_RVA: usize = 0x2623de;
const SG_COUNT_KHIVA_STOLEN: usize = 9;
const SG_COUNT_KHIVA_GUARD: [u8; 9] = [0x48, 0x3b, 0xde, 0x0f, 0x84, 0x58, 0x0f, 0x00, 0x00];
const SG_COUNT_KHIVA_CONT_RVA: usize = 0x2623e7;
const SG_COUNT_KHIVA_EXIT_RVA: usize = 0x26333f;

/// Endgame outer Nuclear War SG wave bounds in `spawnEndgameShips?`:
/// - Top `while` check: `CMP ESI, 0x3; JGE 0x2629c2` at `0x2626b9` (`ESI` =
///   existing nearby SGs, fall-through `0x2626c2`). Needed so `count == 0` skips
///   the loop and `count > 3` can enter when 3+ SGs already exist.
/// - Bottom `while` check: `CMP EAX, 0x3; JL 0x2626e0` at `0x2629b1` (`EAX` =
///   groups spawned this wave `[RBP-0x60]`, fall-through exits at `0x2629ba`).
const SG_COUNT_OUTER_TOP_RVA: usize = 0x2626b9;
const SG_COUNT_OUTER_TOP_STOLEN: usize = 9;
const SG_COUNT_OUTER_TOP_GUARD: [u8; 9] = [0x83, 0xfe, 0x03, 0x0f, 0x8d, 0x00, 0x03, 0x00, 0x00];
const SG_COUNT_OUTER_TOP_CONT_RVA: usize = 0x2626c2;
const SG_COUNT_OUTER_TOP_EXIT_RVA: usize = 0x2629c2;

const SG_COUNT_OUTER_RVA: usize = 0x2629b1;
const SG_COUNT_OUTER_STOLEN: usize = 9;
const SG_COUNT_OUTER_GUARD: [u8; 9] = [0x83, 0xf8, 0x03, 0x0f, 0x8c, 0x26, 0xfd, 0xff, 0xff];
const SG_COUNT_OUTER_CONT_RVA: usize = 0x2626e0;
const SG_COUNT_OUTER_EXIT_RVA: usize = 0x2629ba;

/// Campaign SG city pick (`strikegroups.sprinkle`): after the location scan loop
/// in `restOfEventsPrologueAntIsaiah`, `RBX` holds the chosen `Location*` (first
/// eligible in vector order) — `TEST RBX, RBX; JZ 0x14028fd4b` at `0x28fc27`.
/// The trampoline replaces `RBX` with a uniformly random eligible city instead.
/// Continue at `0x28fc30`; the `JZ` target `0x28fd4b` is the loop tail (skip spawn).
const SG_SPRINKLE_RVA: usize = 0x28fc27;
const SG_SPRINKLE_STOLEN: usize = 9;
const SG_SPRINKLE_GUARD: [u8; 9] = [0x48, 0x85, 0xdb, 0x0f, 0x84, 0x1b, 0x01, 0x00, 0x00];
const SG_SPRINKLE_CONT_RVA: usize = 0x28fc30;
const SG_SPRINKLE_SKIP_RVA: usize = 0x28fd4b;

/// `renderShipPhoto__` (`0x1401c2eb6`): `MOV RCX, [LIB_SHIPS]` (7 bytes -> `0x1401c2ebd`).
/// Resolves custom ship designs from `ship_dirs` without polluting `LIB_SHIPS`.
const RENDER_SHIP_PHOTO_LIB_RVA: usize = 0x1c2eb6;
const RENDER_SHIP_PHOTO_LIB_RESUME_RVA: usize = 0x1c2ebd;
const RENDER_SHIP_PHOTO_LIB_STOLEN: usize = 7;
const RENDER_SHIP_PHOTO_LIB_GUARD: [u8; 16] = [
    0x48, 0x8b, 0x0d, 0xb3, 0x0b, 0x85, 0x03, 0x48, 0x8b, 0x01, 0xff, 0x90, 0xb8, 0x00, 0x00, 0x00,
];

/// `Ship_CloneDesignAndInit` (`0x140209b3a`): `MOV RCX, [LIB_SHIPS]` (7 bytes -> `0x140209b41`).
const CLONE_DESIGN_LIB_RVA: usize = 0x209b3a;
const CLONE_DESIGN_LIB_RESUME_RVA: usize = 0x209b41;
const CLONE_DESIGN_LIB_STOLEN: usize = 7;
const CLONE_DESIGN_LIB_GUARD: [u8; 16] = [
    0x48, 0x8b, 0x0d, 0x2f, 0x9f, 0x80, 0x03, 0x48, 0x85, 0xc9, 0x74, 0x36, 0x48, 0x8b, 0x01, 0xff,
];

// CALL Ship_CloneDesignAndInit in the Runner constructor and the precombat cards.
const GROUND_DEFENSE_CLONE_CALLS: [usize; 2] = [0x004f72, 0x1eb510];
const CLONE_CALL_SIZE: usize = 5;

const GROUND_DEFENSE_SPAWN_RESULT_RVA: usize = 0x004f9b;
const AI_GROUND_SKIP_RVA: usize = 0x0739e9;
const AI_GROUND_RETURN_RVA: usize = 0x073b71;
const AI_GROUND_FIRE_RVA: usize = 0x073b90;

// `AiWeaponController` (`0x14007a8d0`) ground-mode gun-range gates. Both sites
// are `COMISS XMM8, XMM10` (`45 0f 2f c2`) + `JA rel32` (10 bytes), where `XMM8`
// is the target distance and `XMM10` the 700.0 cap from `0x140352840`:
// `0x14007ba29` checks `Body + 0x228` (ground mode) for gun group 0 and
// `0x14007bcfa` does the same for group 1.
const GROUND_FIRE_RANGE_SITES: [(usize, [u8; 10], usize, &str); 2] = [
    (
        0x07ba32,
        [0x45, 0x0f, 0x2f, 0xc2, 0x0f, 0x87, 0xff, 0x01, 0x00, 0x00],
        0x07bc3b,
        "AiWeaponController ground range gate (gun group 0)",
    ),
    (
        0x07bd03,
        [0x45, 0x0f, 0x2f, 0xc2, 0x0f, 0x87, 0xf8, 0x01, 0x00, 0x00],
        0x07bf05,
        "AiWeaponController ground range gate (gun group 1)",
    ),
];
const GROUND_FIRE_RANGE_STOLEN: usize = 10;

// `AiWeaponController` small-caliber gates: `COMISS XMM8, [0x1403548b0]` (1500.0)
// + `JA rel32` (14 bytes), reached only when the zoom flag is set and the gun's
// caliber is <= 10 (`0x14007ba55` / `0x14007bd26`). Unlike the ground-mode gate
// this one runs for every AI creature, so the detour only overrides it while
// `Body + 0x228` (ground mode) is set.
const GROUND_SMALL_CALIBER_SITES: [(usize, [u8; 14], usize, &str); 2] = [
    (
        0x07ba5e,
        [
            0x44, 0x0f, 0x2f, 0x05, 0x4a, 0x8e, 0x2d, 0x00, 0x0f, 0x87, 0xcf, 0x01, 0x00, 0x00,
        ],
        0x07bc3b,
        "AiWeaponController small-caliber range gate (gun group 0)",
    ),
    (
        0x07bd2f,
        [
            0x44, 0x0f, 0x2f, 0x05, 0x79, 0x8b, 0x2d, 0x00, 0x0f, 0x87, 0xc8, 0x01, 0x00, 0x00,
        ],
        0x07bf05,
        "AiWeaponController small-caliber range gate (gun group 1)",
    ),
];
const GROUND_SMALL_CALIBER_STOLEN: usize = 14;

// `AiWeaponController` reach gates: `COMISS XMM8, XMM1` + `JA rel32` (10 bytes),
// where `XMM1` is the gun group's reach (`creature +0x1838` / `+0x183c`, doubled
// when zoomed out). The reach comes from a caliber table (37/57 mm 800, 100/130 mm
// 1500, 180/203/305 mm 3000, 500 with AP), so it sits below `firing_range` for
// small guns. Ground units get `max(reach, firing_range)`.
const GROUND_REACH_SITES: [(usize, [u8; 10], usize, usize, &str); 2] = [
    (
        0x07ba84,
        [0x44, 0x0f, 0x2f, 0xc1, 0x0f, 0x87, 0xad, 0x01, 0x00, 0x00],
        0x07ba8e,
        0x07bc3b,
        "AiWeaponController reach gate (gun group 0)",
    ),
    (
        0x07bd55,
        [0x44, 0x0f, 0x2f, 0xc1, 0x0f, 0x87, 0xa6, 0x01, 0x00, 0x00],
        0x07bd5f,
        0x07bf05,
        "AiWeaponController reach gate (gun group 1)",
    ),
];
const GROUND_REACH_STOLEN: usize = 10;

// Aircraft / missile branch (`0x14007aa2d..0x14007af56`): `CMP byte ptr
// [RDI+0x228], R13B` + `JE` + `MOVAPS XMM9, XMM6` (13 bytes) forces the range `R`
// in `XMM6` to 700 for ground units. Ground units get `max(R, firing_range)`.
const GROUND_AIRCRAFT_RANGE_SITES: [(usize, [u8; 13], usize, &str); 2] = [
    (
        0x07ac72,
        [
            0x44, 0x38, 0xaf, 0x28, 0x02, 0x00, 0x00, 0x74, 0x04, 0x41, 0x0f, 0x28, 0xf1,
        ],
        0x07ac7f,
        "AiWeaponController aircraft range (gun group 0)",
    ),
    (
        0x07ae4f,
        [
            0x44, 0x38, 0xaf, 0x28, 0x02, 0x00, 0x00, 0x74, 0x04, 0x41, 0x0f, 0x28, 0xf1,
        ],
        0x07ae5c,
        "AiWeaponController aircraft range (gun group 1)",
    ),
];
const GROUND_AIRCRAFT_RANGE_STOLEN: usize = 13;

/// `garrisons.ground.firing_range` and the native small-caliber cap, as `f32` bits.
static GROUND_FIRE_RANGE_BITS: AtomicU32 = AtomicU32::new(0);
static NATIVE_SMALL_CALIBER_RANGE_BITS: AtomicU32 = AtomicU32::new(0);
static GROUND_FIRE_RANGE_LOGGED: AtomicUsize = AtomicUsize::new(0);
static GROUND_SMALL_CALIBER_LOGGED: AtomicUsize = AtomicUsize::new(0);

fn report_hook_panic(site: &str) {
    if !LOGGED_HOOK_PANIC.swap(true, Ordering::Relaxed) {
        log::error!("hf_hee: caught panic in {site} detour; falling back safely");
    }
}

unsafe fn verify_site_bytes(
    module: ProcessModule,
    rva: usize,
    expected: &[u8],
    label: &str,
) -> Result<usize, String> {
    let address = module.resolve_rva(rva).map_err(|e| e.to_string())?;
    // SAFETY: `module` is the verified Steam 1.163 executable in `.text`.
    let found = std::slice::from_raw_parts(address as *const u8, expected.len());
    if found != expected {
        return Err(format!(
            "{label} @ {address:#x} has unexpected bytes {found:02x?}"
        ));
    }
    Ok(address)
}

/// Installs detours for every configured pool section into one atomic `PatchSession`.
pub unsafe fn install(pools: ResolvedPools) -> Result<usize, String> {
    if !pools.has_any_edits() {
        log::info!("hf_hee: all pools are vanilla; no detours needed");
        return Ok(0);
    }

    let module = ProcessModule::main().map_err(|e| e.to_string())?;
    let mut session = PatchSession::new();
    let mut installed_count = 0usize;

    if pools.needs_spawn_hook() {
        install_city_spawn_hook(module, &mut session, &pools)?;
        installed_count += 1;
    }

    if !pools.garrisons_ground.is_empty() {
        install_ground_defense_hooks(module, &mut session)?;
        installed_count += 4;
    }

    if let Some(range) = pools.ground_firing_range {
        install_ground_fire_range_hooks(module, &mut session, range)?;
        installed_count += 8;
    }

    if pools.sg_edited || pools.sg_budget.is_some() {
        install_strikegroup_hook(module, &mut session, &pools)?;
        installed_count += 1;
    }

    installed_count += install_extra_escort_hooks(module, &mut session, &pools)?;

    if pools.sg_rider_edited {
        let addr = verify_site_bytes(
            module,
            SG_RIDER_RVA,
            &SG_RIDER_GUARD,
            "spawnEndgameShips phase-3 rider",
        )?;
        let resume = module
            .resolve_rva(SG_RIDER_RESUME_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // `XMM0` holds `RandFloat(0.0, 1.0)` from `0x140262a0c`.
        // Pass `XMM0` as `arg1` (`XMM0` on Win64) and take `RAX` -> `RCX`.
        tramp.preserved_call(detour_pick_sg_rider as *const (), &[], &[], ReturnType::Rax);
        tramp.bytes(&[0x48, 0x89, 0xc1]); // MOV RCX, RAX
        tramp.absolute_jump(resume);
        session
            .detour_trampoline(addr, SG_RIDER_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        installed_count += 1;
    }

    if pools.tarkhan_campaign_edited {
        let addr = verify_site_bytes(
            module,
            TARKHAN_SWITCH_RVA,
            &TARKHAN_SWITCH_GUARD,
            "Tarkhan campaign ship switch",
        )?;
        let resume = module
            .resolve_rva(TARKHAN_SWITCH_RESUME_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // At `0x14028f695` (right after `CALL 0x1400056e0` at `0x14028f690`):
        // - `RSP` is 16-byte aligned (`14028de70` pushed 5 GPRs + `SUB RSP, 0x180`,
        //   plus 8B return address => `RSP % 16 == 0` at every call site in the body!).
        // - Every volatile register (`RAX, RCX, RDX, R8..R11, XMM0..XMM5`) is dead
        //   between `0x14028f695` and `0x14028f783` (`MOV R14, [RSP+0x60]; MOV RCX, [RSP+0x48]`)!
        // - Non-volatile registers (`R13 = NPC*`, `RDI`, `R12`, `RBP`, `XMM6`, `XMM7`, `XMM15`)
        //   are automatically preserved by `extern "C" fn detour_assign_campaign_tarkhan_ship`
        //   and by `0x1400056e0` (`CopyString`), using the caller's existing 32-byte shadow space
        //   without shifting `RSP` into `[RSP+0x48..0x60]` locals!
        tramp.bytes(&[
            0x4c, 0x89, 0xe9, // MOV RCX, R13 (`0x4c` = REX.WR so reg=R13, r/m=RCX!)
            0x48, 0x83, 0xec,
            0x20, // SUB RSP, 0x20 (dedicated Win64 shadow space, 16B aligned)
        ]);
        tramp.absolute_call(detour_assign_campaign_tarkhan_ship as *const ());
        tramp.bytes(&[
            0x48, 0x83, 0xc4, 0x20, // ADD RSP, 0x20
        ]);
        tramp.absolute_jump(resume);
        session
            .detour_trampoline(addr, TARKHAN_SWITCH_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        installed_count += 1;
    }

    if pools.tarkhan_khiva_edited {
        let addr = verify_site_bytes(
            module,
            TARKHAN_KHIVA_RVA,
            &TARKHAN_KHIVA_GUARD,
            "endgameTarkhanShipNames",
        )?;
        let mut tramp = Trampoline::new();
        tramp.absolute_jump(detour_endgame_tarkhan_ship as *const () as usize);
        session
            .detour_trampoline(addr, TARKHAN_KHIVA_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        installed_count += 1;
    }

    if pools.reinforcements_edited {
        let addr = verify_site_bytes(
            module,
            REINFORCE_TIER_RVA,
            &REINFORCE_TIER_GUARD,
            "addReinforceingShips tier dispatch",
        )?;
        let resume = module
            .resolve_rva(REINFORCE_TIER_RESUME_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // At `0x14021b96f`:
        // - `EBX` = `tier` (`0`, `1`, `2`)
        // - `[RSP + 0x60]` = `local_178` (`CVec<EscadraString>`)
        // - All volatile registers are dead; `XMM6..XMM8` are reloaded right after `0x14021bd59`.
        // Using a direct `SUB RSP, 0x20` + `absolute_call` keeps stack offsets crystal clear
        // (`[RSP + 0x80]` = caller's `[RSP + 0x60]`) and preserves Win64 non-volatiles!
        tramp.bytes(&[
            0x48, 0x8d, 0x4c, 0x24, 0x60, // LEA RCX, [RSP + 0x60]
            0x89, 0xda, // MOV EDX, EBX
            0x48, 0x83, 0xec, 0x20, // SUB RSP, 0x20
        ]);
        tramp.absolute_call(detour_populate_reinforcements as *const ());
        tramp.bytes(&[
            0x48, 0x83, 0xc4, 0x20, // ADD RSP, 0x20
            0x4c, 0x8b, 0x74, 0x24, 0x68, // MOV R14, [RSP + 0x68] (`local_178.end`)
            0x48, 0x8b, 0x7c, 0x24, 0x70, // MOV RDI, [RSP + 0x70] (`local_178.capacity_end`)
        ]);
        tramp.absolute_jump(resume);
        session
            .detour_trampoline(addr, REINFORCE_TIER_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        installed_count += 1;
    }

    if pools.traders_edited {
        let addr = verify_site_bytes(
            module,
            TRADE_CONVOY_RVA,
            &TRADE_CONVOY_GUARD,
            "spawnTradeConvoy",
        )?;
        let mut tramp = Trampoline::new();
        tramp.absolute_jump(detour_spawn_trade_convoy as *const () as usize);
        session
            .detour_trampoline(addr, TRADE_CONVOY_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        installed_count += 1;
    }

    if pools.shipworks_edited {
        let addr = verify_site_bytes(
            module,
            SHIPWORKS_TEST_RVA,
            &SHIPWORKS_TEST_GUARD,
            "Fleet_BuildShopOffer",
        )?;
        let mut tramp = Trampoline::new();
        tramp.absolute_jump(detour_shipworks_test_offer as *const () as usize);
        session
            .detour_trampoline(addr, SHIPWORKS_TEST_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        installed_count += 1;
    }

    if let Some(count) = pools.traders_count {
        // `MOV EDX, 0x1e` -> `MOV EDX, count`; resume right after the immediate.
        let addr = verify_site_bytes(
            module,
            TRADER_COUNT_RVA,
            &TRADER_COUNT_GUARD,
            "trader convoy count",
        )?;
        let resume = module
            .resolve_rva(TRADER_COUNT_RESUME_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        tramp.bytes(&[0xba]); // MOV EDX, imm32
        tramp.bytes(&(count as u32).to_le_bytes());
        tramp.absolute_jump(resume);
        session
            .detour_trampoline(addr, TRADER_COUNT_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        log::info!("hf_hee: traders.count -> {count} convoys @ {TRADER_COUNT_RVA:#x}");
        installed_count += 1;
    }

    if let Some(counts) = &pools.sg_wave_counts {
        if counts.campaign <= 0 {
            // Campaign SG loop (`0x28fb4a`..`0x28fd5a`) is bottom-tested (`do ... while`),
            // so patching only `0x28fd4d` still spawns 1 SG on `count == 0`. Skip the loop.
            let addr = verify_site_bytes(
                module,
                SG_COUNT_CAMPAIGN_ENTRY_RVA,
                &SG_COUNT_CAMPAIGN_ENTRY_GUARD,
                "SG campaign wave entry",
            )?;
            let exit = module
                .resolve_rva(SG_COUNT_CAMPAIGN_EXIT_RVA)
                .map_err(|e| e.to_string())?;
            let mut tramp = Trampoline::new();
            tramp.absolute_jump(exit);
            session
                .detour_trampoline(addr, SG_COUNT_CAMPAIGN_ENTRY_STOLEN, tramp)
                .map_err(|e| e.to_string())?;
        } else {
            install_sg_wave_count(
                module,
                &mut session,
                SG_COUNT_CAMPAIGN_RVA,
                &SG_COUNT_CAMPAIGN_GUARD,
                SG_COUNT_CAMPAIGN_STOLEN,
                SG_COUNT_CAMPAIGN_CONT_RVA,
                SG_COUNT_CAMPAIGN_EXIT_RVA,
                0xfe, // CMP ESI, imm32
                Condition::GreaterOrEqual,
                BoundBranch::ConditionalExits,
                counts.campaign,
                "campaign",
            )?;
        }
        install_sg_wave_count(
            module,
            &mut session,
            SG_COUNT_OUTER_TOP_RVA,
            &SG_COUNT_OUTER_TOP_GUARD,
            SG_COUNT_OUTER_TOP_STOLEN,
            SG_COUNT_OUTER_TOP_CONT_RVA,
            SG_COUNT_OUTER_TOP_EXIT_RVA,
            0xfe, // CMP ESI, imm32
            Condition::GreaterOrEqual,
            BoundBranch::ConditionalExits,
            counts.outer,
            "outer-top",
        )?;
        install_sg_wave_count(
            module,
            &mut session,
            SG_COUNT_OUTER_RVA,
            &SG_COUNT_OUTER_GUARD,
            SG_COUNT_OUTER_STOLEN,
            SG_COUNT_OUTER_CONT_RVA,
            SG_COUNT_OUTER_EXIT_RVA,
            0xf8, // CMP EAX, imm32
            Condition::Less,
            BoundBranch::ConditionalContinues,
            counts.outer,
            "outer",
        )?;
        // Khiva assault wave: clamp the walked vector's end pointer instead of a
        // plain counter compare (the loop walks a city vector, not an integer).
        let addr = verify_site_bytes(
            module,
            SG_COUNT_KHIVA_RVA,
            &SG_COUNT_KHIVA_GUARD,
            "SG khiva wave count",
        )?;
        let cont = module
            .resolve_rva(SG_COUNT_KHIVA_CONT_RVA)
            .map_err(|e| e.to_string())?;
        let exit = module
            .resolve_rva(SG_COUNT_KHIVA_EXIT_RVA)
            .map_err(|e| e.to_string())?;
        // 8 bytes per vector element; clamp so the imm32 stays in range.
        let step = (counts.khiva as i64 * 8).clamp(0, i32::MAX as i64) as i32;
        let mut tramp = Trampoline::new();
        tramp.bytes(&[0x48, 0x8d, 0x83]); // LEA RAX, [RBX + step]
        tramp.bytes(&step.to_le_bytes());
        tramp.bytes(&[0x48, 0x39, 0xf0]); // CMP RAX, RSI
        tramp.bytes(&[0x48, 0x0f, 0x4f, 0xc6]); // CMOVG RAX, RSI  -> RAX = min(RBX+step, RSI)
        tramp.bytes(&[0x48, 0x89, 0xc6]); // MOV RSI, RAX    (clamp the walk end)
        tramp.bytes(&[0x48, 0x3b, 0xde]); // CMP RBX, RSI    (re-implement stolen compare)
        let exit_label = tramp.new_label();
        tramp.jump_if(Condition::Equal, exit_label);
        tramp.absolute_jump(cont);
        tramp.bind(exit_label).map_err(|e| e.to_string())?;
        tramp.absolute_jump(exit);
        session
            .detour_trampoline(addr, SG_COUNT_KHIVA_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        let campaign_rva = if counts.campaign <= 0 {
            SG_COUNT_CAMPAIGN_ENTRY_RVA
        } else {
            SG_COUNT_CAMPAIGN_RVA
        };
        log::info!(
            "hf_hee: strikegroups.count -> campaign {} / khiva {} / outer {} @ {campaign_rva:#x} / {SG_COUNT_KHIVA_RVA:#x} / {SG_COUNT_OUTER_TOP_RVA:#x}+{SG_COUNT_OUTER_RVA:#x}",
            counts.campaign, counts.khiva, counts.outer,
        );
        installed_count += 4;
    }

    if pools.sg_sprinkle {
        // Replace the scan result in RBX with a uniformly random eligible city.
        let addr = verify_site_bytes(
            module,
            SG_SPRINKLE_RVA,
            &SG_SPRINKLE_GUARD,
            "SG sprinkle city pick",
        )?;
        let cont = module
            .resolve_rva(SG_SPRINKLE_CONT_RVA)
            .map_err(|e| e.to_string())?;
        let skip = module
            .resolve_rva(SG_SPRINKLE_SKIP_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // RAX = random eligible Location* (0 when none); all volatile registers preserved.
        tramp.preserved_call(detour_pick_sg_city as *const (), &[], &[], ReturnType::Rax);
        tramp.bytes(&[0x48, 0x89, 0xc3]); // MOV RBX, RAX
        tramp.bytes(&[0x48, 0x85, 0xdb]); // TEST RBX, RBX (re-implement stolen test)
        let no_city = tramp.new_label();
        tramp.jump_if(Condition::Equal, no_city);
        tramp.absolute_jump(cont);
        tramp.bind(no_city).map_err(|e| e.to_string())?;
        tramp.absolute_jump(skip);
        session
            .detour_trampoline(addr, SG_SPRINKLE_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
        log::info!(
            "hf_hee: strikegroups.sprinkle on @ {SG_SPRINKLE_RVA:#x} (random eligible city per SG)"
        );
        installed_count += 1;
    }

    if pools.has_any_ship_edits() {
        init_custom_ship_dirs(pools.ship_dirs.clone());
        install_ship_lib_resolver(
            module,
            &mut session,
            RENDER_SHIP_PHOTO_LIB_RVA,
            RENDER_SHIP_PHOTO_LIB_RESUME_RVA,
            RENDER_SHIP_PHOTO_LIB_STOLEN,
            &RENDER_SHIP_PHOTO_LIB_GUARD,
            "renderShipPhoto LIB_SHIPS",
        )?;
        install_ship_lib_resolver(
            module,
            &mut session,
            CLONE_DESIGN_LIB_RVA,
            CLONE_DESIGN_LIB_RESUME_RVA,
            CLONE_DESIGN_LIB_STOLEN,
            &CLONE_DESIGN_LIB_GUARD,
            "Ship_CloneDesignAndInit LIB_SHIPS",
        )?;
        installed_count += 2;
    }

    let _ = RESOLVED_POOLS.set(pools);
    session.install_permanently().map_err(|e| e.to_string())?;
    Ok(installed_count)
}

/// # Safety
/// Install only in the verified Steam 1.163 executable; the call seams are in
/// the AA constructor and card builder, and the AI branch is inside aiShipDriver.
unsafe fn install_ground_defense_hooks(
    module: ProcessModule,
    session: &mut PatchSession,
) -> Result<(), String> {
    let resolve = |rva| module.resolve_rva(rva).map_err(|e| e.to_string());
    for rva in GROUND_DEFENSE_CLONE_CALLS {
        let site = resolve(rva)?;
        let mut tramp = Trampoline::new();
        // Existing Win64 call: aligned RSP, shadow space and clone arguments.
        tramp.absolute_call(detour_clone_ground_defense as *const ());
        tramp.absolute_jump(site + CLONE_CALL_SIZE);
        session
            .detour_trampoline(site, CLONE_CALL_SIZE, tramp)
            .map_err(|e| e.to_string())?;
    }

    // Keep the native spawn call (and its return address) visible to other
    // mods. Here RAX is the live spawn; RBX saves it across the seating call.
    let site = resolve(GROUND_DEFENSE_SPAWN_RESULT_RVA)?;
    let mut tramp = Trampoline::new();
    tramp.bytes(&[0x48, 0x8b, 0xd8, 0x48, 0x8b, 0xc8]); // MOV RBX,RAX; MOV RCX,RAX
    tramp.absolute_call(seat_ground_defense_callback as *const ());
    tramp.bytes(&[
        0x45, 0x33, 0xc0, // XOR R8D,R8D
        0x33, 0xd2, // XOR EDX,EDX
        0x48, 0x8b, 0xc3, // MOV RAX,RBX
    ]);
    tramp.absolute_jump(site + 8);
    session
        .detour_trampoline(site, 8, tramp)
        .map_err(|e| e.to_string())?;

    // The constructor already marks these as kind 2 AA vehicles. Route that
    // kind through the native AA aim/fire tail without the kind-3 wheel gate.
    let site = resolve(AI_GROUND_SKIP_RVA)?;
    let mut tramp = Trampoline::new();
    let ground = tramp.new_label();
    let skip = tramp.new_label();
    tramp.jump_if(Condition::Equal, ground); // Original CMP EAX,2 precedes the hook.
    tramp.absolute_jump(site + 6);
    tramp.bind(ground).map_err(|e| e.to_string())?;
    tramp.bytes(&[0x49, 0xbb]); // MOV R11, scenario-mode address
    tramp.bytes(&SCENARIO_GROUND_DEFENSE_MODE.to_le_bytes());
    tramp.bytes(&[0x41, 0x80, 0x3b, 0x00]); // CMP BYTE PTR [R11],0
    tramp.jump_if(Condition::NotEqual, skip);
    tramp.bytes(&[0x83, 0x7b, 0x48, 0x00]); // CMP DWORD PTR [RBX+0x48],0 (dead)
    tramp.jump_if(Condition::Equal, skip);
    tramp.bytes(&[0x48, 0x83, 0xbb, 0x88, 0, 0, 0, 0]); // CMP QWORD PTR [RBX+0x88],0 (missing bridge)
    tramp.jump_if(Condition::Equal, skip);
    tramp.bytes(&[0x48, 0x8b, 0xcb]); // MOV RCX,RBX
    tramp.absolute_call(prepare_ground_defense_ai_callback as *const ());
    tramp.absolute_jump(resolve(AI_GROUND_FIRE_RVA)?);
    tramp.bind(skip).map_err(|e| e.to_string())?;
    tramp.absolute_jump(resolve(AI_GROUND_RETURN_RVA)?);
    session
        .detour_trampoline(site, 6, tramp)
        .map_err(|e| e.to_string())?;
    Ok(())
}

static GROUND_AI_LOGGED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn prepare_ground_defense_ai_callback(creature: *mut crate::native::Creature) {
    if catch_unwind(AssertUnwindSafe(|| prepare_ground_defense_ai(creature))).is_err() {
        report_hook_panic("ground defense weapon control");
        return;
    }
    if GROUND_AI_LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
        let snapshot = ground_defense_weapon_snapshot(creature)
            .unwrap_or_else(|| "weapon state unavailable".to_string());
        log::info!("hf_hee: ground defense weapon control active ({snapshot})");
    }
}

unsafe extern "C" fn seat_ground_defense_callback(creature: *mut crate::native::Creature) {
    if catch_unwind(AssertUnwindSafe(|| seat_ground_defense(creature))).is_err() {
        report_hook_panic("ground defense placement");
    }
}

/// Replaces both ground-mode gun-range gates in `AiWeaponController` with the
/// configured cap for ground-defense creatures.
///
/// # Safety
/// Install only in the verified Steam 1.163 executable; both sites are the
/// 10-byte `COMISS XMM8, XMM10` + `JA rel32` pair guarded above, `RDI` holds the
/// live `Creature*`, and `XMM10` is only used for this cap between
/// `0x14007b92f` and the function epilogue.
unsafe fn install_ground_fire_range_hooks(
    module: ProcessModule,
    session: &mut PatchSession,
    range: f32,
) -> Result<(), String> {
    let native = native_ground_fire_range().unwrap_or(700.0);
    let native_small = native_small_caliber_range().unwrap_or(1500.0);
    GROUND_FIRE_RANGE_BITS.store(range.to_bits(), Ordering::Relaxed);
    NATIVE_SMALL_CALIBER_RANGE_BITS.store(native_small.to_bits(), Ordering::Relaxed);

    for (rva, guard, skip_rva, label) in GROUND_SMALL_CALIBER_SITES {
        let site = verify_site_bytes(module, rva, &guard, label)?;
        let skip_target = module.resolve_rva(skip_rva).map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // `MOV RCX, RDI` passes the creature so the callback can check ground mode;
        // `MOVAPS XMM10, XMM0` keeps the returned cap.
        tramp.preserved_call(
            detour_ground_small_caliber_range as *const (),
            &[0x48, 0x89, 0xF9],
            &[0x44, 0x0F, 0x28, 0xD0],
            ReturnType::Xmm0,
        );
        tramp.bytes(&[0x45, 0x0F, 0x2F, 0xC2]); // COMISS XMM8, XMM10
        let skip = tramp.new_label();
        tramp.jump_if(Condition::Above, skip);
        tramp.absolute_jump(site + GROUND_SMALL_CALIBER_STOLEN);
        tramp.bind(skip).map_err(|e| e.to_string())?;
        tramp.absolute_jump(skip_target);
        session
            .detour_trampoline(site, GROUND_SMALL_CALIBER_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
    }

    for (rva, guard, continue_rva, skip_rva, label) in GROUND_REACH_SITES {
        let site = verify_site_bytes(module, rva, &guard, label)?;
        let continue_target = module
            .resolve_rva(continue_rva)
            .map_err(|e| e.to_string())?;
        let skip_target = module.resolve_rva(skip_rva).map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // `MAXSS XMM10, [RSP+0x30]` (`f3 44 0f 5f 54 24 30`) raises the returned
        // cap to the native limit saved by `preserved_call`, so a long-reach gun
        // is never shortened. `XMM1` itself is restored by the call.
        tramp.preserved_call(
            detour_ground_fire_range as *const (),
            &[],
            &[0xF3, 0x44, 0x0F, 0x5F, 0x54, 0x24, 0x30],
            ReturnType::Xmm0,
        );
        tramp.bytes(&[0x80, 0xBF, 0x28, 0x02, 0x00, 0x00, 0x00]); // CMP byte ptr [RDI+0x228], 0
        let native_limit = tramp.new_label();
        tramp.jump_if(Condition::Equal, native_limit);
        tramp.bytes(&[0x41, 0x0F, 0x28, 0xCA]); // MOVAPS XMM1, XMM10
        tramp.bind(native_limit).map_err(|e| e.to_string())?;
        tramp.bytes(&[0x44, 0x0F, 0x2F, 0xC1]); // COMISS XMM8, XMM1
        let skip = tramp.new_label();
        tramp.jump_if(Condition::Above, skip);
        tramp.absolute_jump(continue_target);
        tramp.bind(skip).map_err(|e| e.to_string())?;
        tramp.absolute_jump(skip_target);
        session
            .detour_trampoline(site, GROUND_REACH_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
    }

    for (rva, guard, continue_rva, label) in GROUND_AIRCRAFT_RANGE_SITES {
        let site = verify_site_bytes(module, rva, &guard, label)?;
        let continue_target = module
            .resolve_rva(continue_rva)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // `XMM6` holds the computed range and is callee-saved, so it survives the
        // call; the stolen ground test decides whether to raise it.
        tramp.preserved_call(
            detour_ground_fire_range as *const (),
            &[],
            &[0x44, 0x0F, 0x28, 0xD0],
            ReturnType::Xmm0,
        );
        tramp.bytes(&[0x44, 0x38, 0xAF, 0x28, 0x02, 0x00, 0x00]); // CMP byte ptr [RDI+0x228], R13B
        let native_range = tramp.new_label();
        tramp.jump_if(Condition::Equal, native_range);
        tramp.bytes(&[0xF3, 0x41, 0x0F, 0x5F, 0xF2]); // MAXSS XMM6, XMM10
        tramp.bind(native_range).map_err(|e| e.to_string())?;
        tramp.absolute_jump(continue_target);
        session
            .detour_trampoline(site, GROUND_AIRCRAFT_RANGE_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
    }

    for (rva, guard, skip_rva, label) in GROUND_FIRE_RANGE_SITES {
        let site = verify_site_bytes(module, rva, &guard, label)?;
        let skip_target = module.resolve_rva(skip_rva).map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        // `MOVAPS XMM10, XMM0` (`44 0f 28 d0`) keeps the returned cap. `XMM10` is
        // not saved by `preserved_call`, and every other volatile register is
        // restored before the stolen compare runs. The encoding matters: `41 0f
        // 28 d0` is `MOVAPS XMM2, XMM8`, which v0.13.0-v0.13.5 shipped by mistake
        // and left `XMM10` on the native 700.
        tramp.preserved_call(
            detour_ground_fire_range as *const (),
            &[],
            &[0x44, 0x0F, 0x28, 0xD0],
            ReturnType::Xmm0,
        );
        tramp.bytes(&[0x45, 0x0F, 0x2F, 0xC2]); // COMISS XMM8, XMM10
        let skip = tramp.new_label();
        tramp.jump_if(Condition::Above, skip);
        tramp.absolute_jump(site + GROUND_FIRE_RANGE_STOLEN);
        tramp.bind(skip).map_err(|e| e.to_string())?;
        tramp.absolute_jump(skip_target);
        session
            .detour_trampoline(site, GROUND_FIRE_RANGE_STOLEN, tramp)
            .map_err(|e| e.to_string())?;
    }
    log::info!(
        "hf_hee: garrisons.ground.firing_range {range} for ground-defense units (native caps {native} ground / {native_small} small-caliber)"
    );
    Ok(())
}

/// Returns the configured gun-range cap for the creature reaching the gate.
///
/// Both gate sites are only reached while `Body + 0x228` (ground mode) is set, and
/// `AADefense_Constructor` (`0x14000504a`) is the only writer of that flag — it is
/// not a serialized property, so a design file cannot set it. Every creature that
/// reaches the gate is therefore a ground-defense unit, including the ones the
/// native `AADefense_Update` state machine has already moved from AI kind `2` to
/// kind `3` after deployment.
unsafe extern "C" fn detour_ground_fire_range() -> f32 {
    let configured = f32::from_bits(GROUND_FIRE_RANGE_BITS.load(Ordering::Relaxed));
    if GROUND_FIRE_RANGE_LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
        log::info!("hf_hee: ground firing range gate -> {configured}");
    }
    configured
}

/// Returns the small-caliber gun-range cap for `creature`: the configured value
/// while it is in ground mode, the native `1500.0` for every other AI creature.
///
/// This gate is not behind the ground-mode check, so the detour has to test
/// `Body + 0x228` itself; ships keep the native rule.
unsafe extern "C" fn detour_ground_small_caliber_range(
    creature: *mut crate::native::Creature,
) -> f32 {
    let native = f32::from_bits(NATIVE_SMALL_CALIBER_RANGE_BITS.load(Ordering::Relaxed));
    let configured = f32::from_bits(GROUND_FIRE_RANGE_BITS.load(Ordering::Relaxed));
    // SAFETY: `creature` is the live `Creature*` in `RDI` at both gate sites;
    // `read_checked` validates the page before the byte read.
    let ground = unsafe { read_checked::<u8>(creature as usize + CREATURE_GROUND_MODE_OFFSET) }
        .is_some_and(|flag| flag != 0);
    let cap = if ground { configured } else { native };
    if GROUND_SMALL_CALIBER_LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
        log::info!("hf_hee: small-caliber range gate -> {cap} (ground {ground})");
    }
    cap
}

/// Clones the design for this city's ground-defense sites. The native preview
/// clones a single design and reuses it for every card, so one stable choice per
/// city keeps the preview, the battle, and every retry identical.
unsafe fn clone_ground_design(
    vanilla: *const c_char,
    alignment: f32,
    fuel_fraction: f32,
    prize: u8,
) -> usize {
    // SAFETY: This is the original clone target at both Steam 1.163 call sites.
    let clone_design: CloneShipDesignAndInitFn = std::mem::transmute(FN_CLONE_SHIP_DESIGN_AND_INIT);
    let chosen = catch_unwind(AssertUnwindSafe(|| {
        let city = ground_defense_city_key()?;
        let entries = &RESOLVED_POOLS.get()?.garrisons_ground;
        let hash = city.key ^ (city.key >> 32);
        let start = (hash as usize).checked_rem(entries.len())?;
        for entry in entries.iter().cycle().skip(start).take(entries.len()) {
            let name = entry.c_name.as_ptr();
            if lookup_design_creature(name).is_some() {
                let cloned = clone_design(name, alignment, fuel_fraction, prize);
                if cloned != 0 {
                    log::info!(
                        "hf_hee: ground defense for city {:?} ({} key {:#x}): {}",
                        city.name,
                        city.source,
                        city.key,
                        entry.name
                    );
                    return Some(cloned);
                }
            }
        }
        None
    }));
    match chosen {
        Ok(Some(cloned)) => return cloned,
        Ok(None) => {}
        Err(_) => report_hook_panic("ground defense clone"),
    }
    clone_design(vanilla, alignment, fuel_fraction, prize)
}

/// Replaces the native clone call on the game thread; the caller still owns the
/// returned native Node. Both sites pass the normal Runner name as `vanilla`.
unsafe extern "C" fn detour_clone_ground_defense(
    vanilla: *const c_char,
    alignment: f32,
    fuel_fraction: f32,
    prize: u8,
) -> usize {
    clone_ground_design(vanilla, alignment, fuel_fraction, prize)
}

/// # Safety
/// Install only in the verified Steam 1.163 executable. The selected sites
/// are native game-thread call boundaries with 16-byte-aligned RSP, no live
/// volatile values, and initialized, exclusively writable roster vectors.
unsafe fn install_extra_escort_hooks(
    module: ProcessModule,
    session: &mut PatchSession,
    pools: &ResolvedPools,
) -> Result<usize, String> {
    let mut installed = 0;
    if (pools.tactical_air_extra.is_some() || pools.tactical_missile_extra.is_some())
        && !pools.spawn_ships_edited
        && !pools.tactical_ship_count_enabled()
    {
        // After CVec assignment at 0x205901: R15 is the output, XMM15 is
        // chanceA, and [RBP+0xd0] is chanceB. Resume at local-vector cleanup.
        let site = module
            .resolve_rva(NATIVE_TACTICAL_PACKAGES_RVA)
            .map_err(|e| e.to_string())?;
        let resume = module
            .resolve_rva(NATIVE_TACTICAL_CLEANUP_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        tramp.bytes(&[
            0x49, 0x8b, 0xcf, // MOV RCX, R15
            0x41, 0x0f, 0x28, 0xcf, // MOVAPS XMM1, XMM15
            0xf3, 0x0f, 0x10, 0x95, 0xd0, 0, 0, 0, // MOVSS XMM2, [RBP+0xd0]
        ]);
        tramp.absolute_call(detour_native_tactical_packages as *const ());
        tramp.absolute_jump(resume);
        session
            .detour_trampoline(site, 7, tramp)
            .map_err(|e| e.to_string())?;
        installed += 1;
    }

    if pools.strikegroup_extra.is_some() && !pools.sg_edited {
        // Shared Strike Group builder, after all native extras and before the
        // fleet constructor's argument setup at 0x2085c7. Its roster is at RSP+0x30.
        let site = module
            .resolve_rva(NATIVE_STRIKEGROUP_ROSTER_READY_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        tramp.bytes(&[0x48, 0x8d, 0x4c, 0x24, 0x30]); // LEA RCX, [RSP+0x30]
        tramp.absolute_call(detour_native_strikegroup_extra as *const ());
        tramp.bytes(&[
            0x89, 0x7c, 0x24, 0x28, // MOV [RSP+0x28], EDI
            0x48, 0x8b, 0x45, 0x88, // MOV RAX, [RBP-0x78]
        ]);
        tramp.absolute_jump(site + 8);
        session
            .detour_trampoline(site, 8, tramp)
            .map_err(|e| e.to_string())?;
        installed += 1;
    }

    if pools.hire_extra.is_some() {
        // Immediately after the paid city's draft call. The draft at [RBP-0x80]
        // can be native or Rust. The cap at [RSP+0x74] is a local countdown.
        let site = module
            .resolve_rva(NATIVE_HIRE_ROSTER_READY_RVA)
            .map_err(|e| e.to_string())?;
        let mut tramp = Trampoline::new();
        tramp.bytes(&[0x48, 0x8d, 0x4d, 0x80]); // LEA RCX, [RBP-0x80]
        tramp.absolute_call(detour_paid_hire_extra as *const ());
        tramp.bytes(&[0x89, 0x44, 0x24, 0x74]); // MOV [RSP+0x74], EAX
        tramp.absolute_jump(site + 8);
        session
            .detour_trampoline(site, 8, tramp)
            .map_err(|e| e.to_string())?;
        installed += 1;
    }
    Ok(installed)
}

/// # Safety
/// `module` must be the loaded Steam 1.163 executable during mod initialization.
/// The guard covers the native prologue; pool ID is in R8D and budget in XMM1
/// (see the [spawn ABI audit](https://github.com/mxtrnhf/hf_notes/blob/master/docs/findings/strategy/enemy-ship-pools.md#11-real-abi-registerstack-verified)).
unsafe fn install_city_spawn_hook(
    module: ProcessModule,
    session: &mut PatchSession,
    pools: &ResolvedPools,
) -> Result<(), String> {
    let addr = verify_site_bytes(
        module,
        SPAWN_SHIPS_RVA,
        &SPAWN_SHIPS_GUARD,
        "somethingSpawnShips",
    )?;
    let mut tramp = Trampoline::new();
    emit_city_budget_scaling(&mut tramp, pools)?;

    let rust_spawn = detour_spawn_ships as *const () as usize;
    if pools.spawn_ships_edited {
        tramp.absolute_jump(rust_spawn);
    } else {
        // Budget-only cases use the native draft; tactical sizes need Rust only for pool 0.
        let city_package = tramp.new_label();
        let resize_packages = pools.tactical_ship_count_enabled();
        if resize_packages {
            tramp.bytes(&[0x45, 0x85, 0xc0]); // TEST R8D, R8D
            tramp.jump_if(Condition::Equal, city_package);
        }
        tramp.bytes(&SPAWN_SHIPS_GUARD[..SPAWN_SHIPS_STOLEN]);
        tramp.absolute_jump(addr + SPAWN_SHIPS_STOLEN);
        if resize_packages {
            tramp.bind(city_package).map_err(|e| e.to_string())?;
            tramp.absolute_jump(rust_spawn);
        }
    }
    session
        .detour_trampoline(addr, SPAWN_SHIPS_STOLEN, tramp)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Scales the incoming XMM1 budget only for garrisons and paid offers. EAX and
/// XMM4 are volatile scratch registers, not arguments to `somethingSpawnShips`.
fn emit_city_budget_scaling(tramp: &mut Trampoline, pools: &ResolvedPools) -> Result<(), String> {
    for (pool_id, multiplier) in [
        (GARRISON_POOL_ID, pools.garrison_budget_multiplier),
        (MERC_CITIES_CAMPAIGN_POOL_ID, pools.hire_budget_multiplier),
    ] {
        let Some(multiplier) = multiplier else {
            continue;
        };
        let next_pool = tramp.new_label();
        tramp.bytes(&[0x41, 0x83, 0xf8, pool_id as u8]); // CMP R8D, pool_id
        tramp.jump_if(Condition::NotEqual, next_pool);
        tramp.bytes(&[0xb8]); // MOV EAX, multiplier bits
        tramp.bytes(&multiplier.to_bits().to_le_bytes());
        tramp.bytes(&[0x66, 0x0f, 0x6e, 0xe0]); // MOVD XMM4, EAX
        tramp.bytes(&[0xf3, 0x0f, 0x59, 0xcc]); // MULSS XMM1, XMM4

        // The native budget draft has no ship-count limit. Cap the product,
        // including positive overflow, before passing it to either draft path.
        tramp.bytes(&[0xb8]); // MOV EAX, cap bits
        tramp.bytes(&MAX_COMBAT_BUDGET.to_bits().to_le_bytes());
        tramp.bytes(&[0x66, 0x0f, 0x6e, 0xe0]); // MOVD XMM4, EAX
        tramp.bytes(&[0xf3, 0x0f, 0x5d, 0xcc]); // MINSS XMM1, XMM4
        tramp.bind(next_pool).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// # Safety
/// `module` must be the loaded Steam 1.163 executable during mod initialization.
/// The builder takes its combat-value budget in XMM0; the guarded entry and
/// roster behavior are documented in the [Strike Group audit](https://github.com/mxtrnhf/hf_notes/blob/master/docs/findings/strategy/enemy-ship-pools.md#2-endgame_buildescadra-strike-groups-0x1402077c00x14020865f).
unsafe fn install_strikegroup_hook(
    module: ProcessModule,
    session: &mut PatchSession,
    pools: &ResolvedPools,
) -> Result<(), String> {
    let addr = verify_site_bytes(
        module,
        STRIKEGROUPS_RVA,
        &STRIKEGROUPS_GUARD,
        "Endgame_BuildEscadra",
    )?;
    let mut tramp = Trampoline::new();
    if let Some(budget) = pools.sg_budget {
        tramp.bytes(&[0xb8]); // MOV EAX, budget bits
        tramp.bytes(&budget.to_bits().to_le_bytes());
        tramp.bytes(&[0x66, 0x0f, 0x6e, 0xc0]); // MOVD XMM0, EAX
    }
    if pools.sg_edited {
        tramp.absolute_jump(detour_build_strikegroup as *const () as usize);
    } else {
        tramp.bytes(&STRIKEGROUPS_GUARD[..STRIKEGROUPS_STOLEN]);
        tramp.absolute_jump(addr + STRIKEGROUPS_STOLEN);
    }
    session
        .detour_trampoline(addr, STRIKEGROUPS_STOLEN, tramp)
        .map_err(|e| e.to_string())?;
    Ok(())
}

unsafe fn install_ship_lib_resolver(
    module: ProcessModule,
    session: &mut PatchSession,
    rva: usize,
    resume_rva: usize,
    stolen: usize,
    guard: &[u8; 16],
    label: &str,
) -> Result<(), String> {
    let addr = verify_site_bytes(module, rva, guard, label)?;
    let resume = module.resolve_rva(resume_rva).map_err(|e| e.to_string())?;
    let mut tramp = Trampoline::new();
    // `RDX` holds `name_cstr`; pass `RDX` -> `RCX` and receive `Node*` in `RAX`.
    tramp.preserved_call(
        resolve_ship_library_for_name as *const (),
        &[0x48, 0x89, 0xd1], // MOV RCX, RDX
        &[],
        ReturnType::Rax,
    );
    tramp.bytes(&[0x48, 0x89, 0xc1]); // MOV RCX, RAX
    tramp.absolute_jump(resume);
    session
        .detour_trampoline(addr, stolen, tramp)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Which resume the conditional branch targets after `CMP reg, count`.
enum BoundBranch {
    /// Vanilla `JGE`-style: conditional branch exits the loop, fall-through continues.
    ConditionalExits,
    /// Vanilla `JL`-style: conditional branch continues the loop, fall-through exits.
    ConditionalContinues,
}

/// Installs a Strike Group wave loop-bound hook: replaces the stolen
/// `CMP reg, vanilla_count; Jcc` with `CMP reg, count; Jcc` (same polarity,
/// new 32-bit immediate), branching to the original continue/exit addresses.
unsafe fn install_sg_wave_count(
    module: ProcessModule,
    session: &mut PatchSession,
    rva: usize,
    guard: &[u8],
    stolen: usize,
    cont_rva: usize,
    exit_rva: usize,
    cmp_reg_modrm: u8,
    condition: Condition,
    branch: BoundBranch,
    count: i32,
    wave: &str,
) -> Result<(), String> {
    let addr = verify_site_bytes(module, rva, guard, &format!("SG {wave} wave count"))?;
    let cont = module.resolve_rva(cont_rva).map_err(|e| e.to_string())?;
    let exit = module.resolve_rva(exit_rva).map_err(|e| e.to_string())?;
    let mut tramp = Trampoline::new();
    tramp.bytes(&[0x81, cmp_reg_modrm]); // CMP reg, imm32
    tramp.bytes(&(count as u32).to_le_bytes());
    match branch {
        BoundBranch::ConditionalExits => {
            let exit_label = tramp.new_label();
            tramp.jump_if(condition, exit_label);
            tramp.absolute_jump(cont);
            tramp.bind(exit_label).map_err(|e| e.to_string())?;
            tramp.absolute_jump(exit);
        }
        BoundBranch::ConditionalContinues => {
            let cont_label = tramp.new_label();
            tramp.jump_if(condition, cont_label);
            tramp.absolute_jump(exit);
            tramp.bind(cont_label).map_err(|e| e.to_string())?;
            tramp.absolute_jump(cont);
        }
    }
    session
        .detour_trampoline(addr, stolen, tramp)
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Strike Group city sprinkle (`strikegroups.sprinkle`, `0x14028fc27`)
// ---------------------------------------------------------------------------

/// Eligibility filters copied from the vanilla scan at `0x14028fbd8`/`0x14028fbe1`
/// (same checks in the convoy loop at `0x14028ff70`/`0x14028ff79`):
/// dword `[loc+0x2e8] >= 2` and float `[loc+0x248] != 0.0`.
unsafe fn location_eligible(loc: usize) -> bool {
    if loc == 0 {
        return false;
    }
    let kind_state = read_checked::<i32>(loc + LOCATION_KIND_STATE_OFFSET).unwrap_or(0);
    let flag = read_checked::<f32>(loc + LOCATION_FLAG_OFFSET).unwrap_or(0.0);
    kind_state >= 2 && flag != 0.0
}

/// Picks a uniformly random eligible city from `Profile::locations` for one
/// campaign Strike Group, replacing vanilla's first-eligible-in-vector-order
/// pick (which stacks high `count` values onto a single city).
unsafe fn pick_sg_city_inner() -> usize {
    let profile = get_profile();
    if profile == 0 {
        return 0;
    }
    let Some(begin) = read_checked::<usize>(profile + PROFILE_LOCATIONS_OFFSET) else {
        return 0;
    };
    let Some(end) = read_checked::<usize>(profile + PROFILE_LOCATIONS_OFFSET + 8) else {
        return 0;
    };
    if begin == 0 || end < begin {
        return 0;
    }
    // Bounded walk: stride-8 pointer slots, clamped (a profile has ~100 cities).
    let slots = ((end - begin) / 8).min(4096);
    let mut eligible = 0usize;
    for i in 0..slots {
        let loc = read_checked::<usize>(begin + i * 8).unwrap_or(0);
        if location_eligible(loc) {
            eligible += 1;
        }
    }
    if eligible == 0 {
        return 0;
    }
    let mut pick = hge_rand_int(0, eligible as i32 - 1) as usize;
    for i in 0..slots {
        let loc = read_checked::<usize>(begin + i * 8).unwrap_or(0);
        if location_eligible(loc) {
            if pick == 0 {
                return loc;
            }
            pick -= 1;
        }
    }
    0
}

unsafe extern "C" fn detour_pick_sg_city() -> usize {
    match catch_unwind(AssertUnwindSafe(|| pick_sg_city_inner())) {
        Ok(picked) => picked,
        Err(_) => {
            report_hook_panic("strikegroups.sprinkle");
            0
        }
    }
}

// ---------------------------------------------------------------------------
// 1. `somethingSpawnShips` (`0x140203b80`)
//    ABI: `(RCX = out_vec, XMM1 = budget, R8D = pool_id, XMM3 = chance_a,
//           [RSP+0x28] = chance_b, [RSP+0x30] = any_size)`
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_spawn_ships(
    out_vec: *mut RawStringVec,
    budget: f32,
    pool_id: i32,
    chance_a: f32,
    chance_b: f32,
    any_size: u8,
) {
    if catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the verified game-thread caller owns and exclusively lends
        // the initialized output vector for the duration of this hook.
        unsafe { run_spawn_ships(out_vec, budget, pool_id, chance_a, chance_b, any_size != 0) };
    }))
    .is_err()
    {
        report_hook_panic("somethingSpawnShips");
    }
}

/// Draws a zero-based index from the game RNG, or `None` for an unsupported range.
///
/// # Safety
/// Call on the Steam 1.163 game thread; HGE mutates its shared RNG state.
unsafe fn rand_index(len: usize) -> Option<usize> {
    // HGE computes `max - min + 1` in 32 bits. Keep the zero-based range positive.
    let max = i32::try_from(len).ok()?.checked_sub(1)?;
    if max < 0 {
        return None;
    }
    let index = usize::try_from(hge_rand_int(0, max)).ok()?;
    (index < len).then_some(index)
}

/// # Safety
/// Call on the game thread with validated positive, ordered bounds from the config.
unsafe fn roll_size(bounds: ShipCount) -> usize {
    hge_rand_int(bounds.min, bounds.max) as usize
}

/// # Safety
/// Call from the Steam 1.163 spawn hook on the game thread. When non-null, the
/// aligned `out_vec` must be a live native vector, exclusively writable until return.
unsafe fn run_spawn_ships(
    out_vec: *mut RawStringVec,
    budget: f32,
    pool_id: i32,
    mut chance_a: f32,
    mut chance_b: f32,
    any_size: bool,
) {
    if out_vec.is_null() {
        return;
    }
    clear_game_string_vec(out_vec);

    let Some(pools) = RESOLVED_POOLS.get() else {
        return;
    };

    let is_city_garrison = pool_id == GARRISON_POOL_ID;
    let endwar_garrison = is_city_garrison && is_endwar();
    let entries: &[PoolEntry] = match pool_id {
        GARRISON_POOL_ID if endwar_garrison => &pools.garrisons_endgame,
        GARRISON_POOL_ID => &pools.garrisons_campaign,
        MERC_CITIES_CAMPAIGN_POOL_ID => &pools.mercs_cities_campaign,
        MERC_CITIES_ENDGAME_POOL_ID => &pools.mercs_cities_endgame,
        1 => &pools.pool_1_dead,
        3 => &pools.pool_3_dead,
        _ => &[],
    };
    append_budgeted_city_roster(out_vec, entries, budget, any_size);
    if is_city_garrison {
        if let Some(op) = pools.tactical_air_count_op {
            chance_a = op.apply_float(chance_a);
        }
        if let Some(op) = pools.tactical_missile_count_op {
            chance_b = op.apply_float(chance_b);
        }
    }
    append_tactical_packages(out_vec, pools, chance_a, chance_b, false);
}

unsafe extern "C" fn detour_native_tactical_packages(
    out_vec: *mut RawStringVec,
    chance_a: f32,
    chance_b: f32,
) {
    if catch_unwind(AssertUnwindSafe(|| {
        if let Some(pools) = RESOLVED_POOLS.get() {
            // SAFETY: R15 at 0x205906 is the caller's aligned, initialized
            // output vector, exclusively lent on the game thread.
            append_tactical_packages(out_vec, pools, chance_a, chance_b, true);
        }
    }))
    .is_err()
    {
        report_hook_panic("native tactical packages");
    }
}

unsafe extern "C" fn detour_paid_hire_extra(out_vec: *mut RawStringVec) -> usize {
    match catch_unwind(AssertUnwindSafe(|| {
        let Some(extra) = RESOLVED_POOLS
            .get()
            .and_then(|pools| pools.hire_extra.as_ref())
        else {
            return NATIVE_HIRE_OFFER_CAP;
        };
        let escorts = roll_extra_escorts(extra);
        if escorts.is_empty() {
            return NATIVE_HIRE_OFFER_CAP;
        }
        // SAFETY: At 0x2a8347 the paid city caller lends its initialized,
        // aligned draft vector. Only names beyond the original five-offer
        // cap are discarded; the caller still owns the backing buffer.
        let original_offers = game_string_vec_len(out_vec).min(NATIVE_HIRE_OFFER_CAP);
        truncate_game_string_vec(out_vec, original_offers);
        let limit = original_offers + escorts.len();
        append_roster_names(out_vec, escorts);
        limit
    })) {
        Ok(limit) => limit,
        Err(_) => {
            report_hook_panic("mercs.extra_escort");
            NATIVE_HIRE_OFFER_CAP
        }
    }
}

/// # Safety
/// Use on the game thread with a live design library and an aligned, initialized
/// native vector exclusively writable by this call.
unsafe fn append_budgeted_city_roster(
    out_vec: *mut RawStringVec,
    entries: &[PoolEntry],
    budget: f32,
    any_size: bool,
) {
    let prices: Vec<_> = entries
        .iter()
        .map(|entry| lookup_design_strength(entry.c_name.as_ptr()))
        .collect();
    let picked = roll_spawn_ships_indices(&prices, budget, any_size, false, |len| rand_index(len));
    append_roster_names(
        out_vec,
        picked.into_iter().filter_map(|index| entries.get(index)),
    );
}

/// # Safety
/// Use on the game thread with an initialized design library and an aligned,
/// initialized output vector exclusively writable until return.
unsafe fn append_tactical_packages(
    out_vec: *mut RawStringVec,
    pools: &ResolvedPools,
    air_chance: f32,
    missile_chance: f32,
    native_draft: bool,
) {
    // Both draws are made even for callers that pass zero chances.
    let before_air = game_string_vec_len(out_vec);
    if hge_rand_float(0.0, 1.0) < air_chance && !pools.tactical_air.is_empty() {
        if let Some(bounds) = pools.tactical_air_ship_count {
            let target = roll_size(bounds);
            let carriers = available_designs(&pools.tactical_air);
            append_random_designs(out_vec, &carriers, target);
        } else if native_draft {
            // `0x20592b`: native air adds Longbow without another RNG draw.
            push_game_string(out_vec, c"Longbow".as_ptr());
        } else if let Some(carrier) = pick_design(&pools.tactical_air) {
            push_game_string(out_vec, carrier.c_name.as_ptr());
        }
    }
    let before_missile = game_string_vec_len(out_vec);
    if hge_rand_float(0.0, 1.0) < missile_chance {
        append_tactical_missile_package(out_vec, pools);
    }
    let missile_spawned = game_string_vec_len(out_vec) > before_missile;

    // Roll escorts after both core packages. Air extra rolls must not change
    // whether the same city gets its normal missile group.
    if before_missile > before_air {
        append_extra_escorts(out_vec, pools.tactical_air_extra.as_ref());
    }
    if missile_spawned {
        append_extra_escorts(out_vec, pools.tactical_missile_extra.as_ref());
    }
}

/// # Safety
/// Call on the game thread with a live design library and HGE RNG. Only
/// Rust-owned names are returned; missing native designs are not candidates.
unsafe fn roll_extra_escorts(extra: &ExtraEscortPool) -> Vec<&PoolEntry> {
    let candidates = available_designs(&extra.entries);
    if candidates.is_empty() {
        return Vec::new();
    }
    (0..extra.count)
        .filter_map(|_| {
            if extra.chance == 1.0 || f64::from(hge_rand_float(0.0, 1.0)) < extra.chance {
                pick_design(&candidates).copied()
            } else {
                None
            }
        })
        .collect()
}

/// # Safety
/// Call on the game thread with a live design library and an initialized,
/// aligned native string vector exclusively writable by this call.
unsafe fn append_extra_escorts(out_vec: *mut RawStringVec, extra: Option<&ExtraEscortPool>) {
    if let Some(extra) = extra {
        append_roster_names(out_vec, roll_extra_escorts(extra));
    }
}

/// # Safety
/// Call on the game thread with a live design library. Returns borrowed names
/// from `entries`, never references to native designs.
unsafe fn available_designs(entries: &[PoolEntry]) -> Vec<&PoolEntry> {
    entries
        .iter()
        .filter(|entry| lookup_design_creature(entry.c_name.as_ptr()).is_some())
        .collect()
}

/// # Safety
/// Call on the game thread; draws from HGE's RNG when the slice is nonempty.
unsafe fn pick_design<T>(entries: &[T]) -> Option<&T> {
    entries.get(rand_index(entries.len())?)
}

/// # Safety
/// Use on the game thread with an initialized native vector exclusively writable
/// until return. The game copies names into its own allocations.
unsafe fn append_random_designs(out_vec: *mut RawStringVec, entries: &[&PoolEntry], count: usize) {
    if entries.is_empty() {
        return;
    }
    for _ in 0..count {
        let Some(entry) = pick_design(entries) else {
            break;
        };
        push_game_string(out_vec, entry.c_name.as_ptr());
    }
}

/// # Safety
/// Use on the game thread with a live design library and an initialized native
/// vector exclusively writable until return.
unsafe fn append_tactical_missile_package(out_vec: *mut RawStringVec, pools: &ResolvedPools) {
    if let Some(bounds) = pools.tactical_missile_ship_count {
        let target = roll_size(bounds);
        let ships = available_designs(&pools.tactical_missile_ships);
        let escorts = available_designs(&pools.tactical_missile_escorts);
        if ships.is_empty() {
            append_random_designs(out_vec, &escorts, target);
        } else {
            append_random_designs(out_vec, &ships, 1);
            let escort_count = usize::from(target >= 2 && !escorts.is_empty());
            append_random_designs(out_vec, &escorts, escort_count);
            append_random_designs(out_vec, &ships, target - 1 - escort_count);
        }
        return;
    }
    if !pools.tactical_missile_edited {
        // Exact vanilla `chanceB` sequence (`0x140205976`..`0x140205a4c`):
        push_game_string(out_vec, c"Tarantul".as_ptr());
        push_game_string(out_vec, c"Hound".as_ptr());
        if hge_rand_float(0.0, 1.0) > 0.5 {
            push_game_string(out_vec, c"Eagle".as_ptr());
        }
        if hge_rand_float(0.0, 1.0) > 0.5 {
            push_game_string(out_vec, c"Tarantul MRL".as_ptr());
        }
        return;
    }

    let ships = &pools.tactical_missile_ships;
    if let Some(first) = pick_design(ships) {
        push_game_string(out_vec, first.c_name.as_ptr());
        for _ in 1..ships.len().min(3) {
            if hge_rand_float(0.0, 1.0) > 0.5 {
                if let Some(extra) = pick_design(ships) {
                    push_game_string(out_vec, extra.c_name.as_ptr());
                }
            }
        }
    }
    if let Some(escort) = pick_design(&pools.tactical_missile_escorts) {
        push_game_string(out_vec, escort.c_name.as_ptr());
    }
}

// ---------------------------------------------------------------------------
// 2. `Endgame_BuildEscadra` (`0x1402077c0`)
//    ABI: `(XMM0 = budget, XMM1 = variant, R8 = spawn_pos, R9 = escadra_name,
//           [RSP+0x28] = typhon_flag)` -> `RAX = Escadra*`
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_build_strikegroup(
    budget: f32,
    variant: f32,
    spawn_pos: *const Vec2,
    escadra_name: *const c_char,
    typhon_flag: u8,
) -> usize {
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the verified game-thread caller lends the position and
        // null-terminated fleet name for the duration of fleet construction.
        unsafe { run_build_strikegroup(budget, variant, spawn_pos, escadra_name, typhon_flag != 0) }
    })) {
        Ok(escadra) => escadra,
        Err(_) => {
            report_hook_panic("Endgame_BuildEscadra");
            0
        }
    }
}

unsafe extern "C" fn detour_native_strikegroup_extra(names: *mut RawStringVec) {
    if catch_unwind(AssertUnwindSafe(|| {
        if let Some(pools) = RESOLVED_POOLS.get() {
            // SAFETY: At 0x2085c7 the native game-thread builder exclusively
            // lends its aligned, initialized roster before passing it to the
            // fleet constructor. The builder retains ownership.
            append_extra_escorts(names, pools.strikegroup_extra.as_ref());
        }
    }))
    .is_err()
    {
        report_hook_panic("strikegroups.extra_escort");
    }
}

/// # Safety
/// The game thread must have a live profile and design library. `spawn_pos`
/// must point to a readable, aligned `Vec2`, and `escadra_name` to a readable
/// C string, both valid until the native fleet constructor returns.
unsafe fn run_build_strikegroup(
    budget: f32,
    variant: f32,
    spawn_pos: *const Vec2,
    escadra_name: *const c_char,
    include_khiva_hull: bool,
) -> usize {
    let Some(pools) = RESOLVED_POOLS.get() else {
        return 0;
    };

    let hard_mode = is_hard_mode();
    let far_or_hard = is_far_from_ur_or_hard(spawn_pos);

    let mut names_vec = build_budgeted_strikegroup_roster(
        pools,
        budget,
        hard_mode,
        far_or_hard,
        include_khiva_hull,
    );

    // SAFETY: this stack header owns the name buffer allocated by the game.
    // The constructor borrows the names; only this caller destroys the buffer.
    let escadra = create_escadra_from_ships(
        &mut names_vec,
        variant,
        STRIKEGROUP_ROLE,
        spawn_pos,
        escadra_name,
        0,
    );
    destroy_game_string_vec(&mut names_vec);
    escadra
}

/// # Safety
/// Call on the game thread with a live design library. The caller owns the
/// returned scratch header and must destroy its buffer with the native CRT.
unsafe fn build_budgeted_strikegroup_roster(
    pools: &ResolvedPools,
    budget: f32,
    hard_mode: bool,
    far_or_hard: bool,
    include_khiva_hull: bool,
) -> RawStringVec {
    let (flagships, fill_ships) = strikegroup_core_pools(pools, far_or_hard);
    let flagship_prices: Vec<f32> = flagships
        .iter()
        .map(|e| lookup_design_strength(e.c_name.as_ptr()))
        .collect();
    let fill_prices: Vec<f32> = fill_ships
        .iter()
        .map(|e| lookup_design_strength(e.c_name.as_ptr()))
        .collect();

    let (flagship, fill) =
        roll_strikegroup_indices(&flagship_prices, &fill_prices, budget, |len| {
            rand_index(len)
        });

    let mut names = RawStringVec::zeroed();
    let core = flagship
        .and_then(|index| flagships.get(index))
        .into_iter()
        .chain(fill.into_iter().filter_map(|index| fill_ships.get(index)));
    append_roster_names(&mut names, core);

    let escort_chance = strikegroup_escort_chance(hard_mode);
    for entries in strikegroup_escort_pools(pools, far_or_hard) {
        if !entries.is_empty() && hge_rand_float(0.0, 1.0) < escort_chance {
            append_roster_names(&mut names, pick_design(entries));
        }
    }
    if include_khiva_hull {
        append_roster_names(&mut names, pick_design(&pools.sg_extra_khiva));
    }
    append_extra_escorts(&mut names, pools.strikegroup_extra.as_ref());
    names
}

fn strikegroup_core_pools(
    pools: &ResolvedPools,
    far_or_hard: bool,
) -> (&[PoolEntry], &[PoolEntry]) {
    if far_or_hard {
        (&pools.sg_flagships_hard, &pools.sg_ships_hard)
    } else {
        (&pools.sg_flagships_normal, &pools.sg_ships_normal)
    }
}

fn strikegroup_escort_chance(hard_mode: bool) -> f32 {
    if hard_mode {
        0.50
    } else {
        0.25
    }
}

fn strikegroup_escort_pools(
    pools: &ResolvedPools,
    far_or_hard: bool,
) -> impl Iterator<Item = &[PoolEntry]> {
    // The missile roll is gated by distance/difficulty; the carrier roll isn't.
    [
        far_or_hard.then_some(pools.sg_extra_missile.as_slice()),
        Some(pools.sg_extra_carriers.as_slice()),
    ]
    .into_iter()
    .flatten()
}

/// # Safety
/// Use on the game thread with an initialized native vector exclusively writable
/// for the duration of this call. All names are copied into that vector.
unsafe fn append_roster_names<'a>(
    out: *mut RawStringVec,
    entries: impl IntoIterator<Item = &'a PoolEntry>,
) {
    for entry in entries {
        push_game_string(out, entry.c_name.as_ptr());
    }
}

// ---------------------------------------------------------------------------
// 3. `spawnEndgameShips?` phase-3 rider (`0x140262a19` -> `0x140262a28`)
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_pick_sg_rider(roll_0_to_1: f32) -> *const c_char {
    match catch_unwind(AssertUnwindSafe(|| pick_sg_rider_inner(roll_0_to_1))) {
        Ok(ptr) => ptr,
        Err(_) => {
            report_hook_panic("sg_endgame_rider");
            c"Tarantul".as_ptr()
        }
    }
}

unsafe fn pick_sg_rider_inner(roll_0_to_1: f32) -> *const c_char {
    let Some(pools) = RESOLVED_POOLS.get() else {
        return if (roll_0_to_1 as f64) < 0.66 {
            c"Tarantul".as_ptr()
        } else {
            c"Tarantul ARM".as_ptr()
        };
    };
    let list = &pools.sg_endgame_rider;
    if list.is_empty() {
        return c"".as_ptr();
    }
    let count = list.len();
    let idx = ((roll_0_to_1.clamp(0.0, 0.999_999) * (count as f32)) as usize).min(count - 1);
    list[idx].c_name.as_ptr()
}

// ---------------------------------------------------------------------------
// 4. Campaign Tarkhan ship switch (`0x14028f695` -> `0x14028f783`)
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_assign_campaign_tarkhan_ship(npc_ptr: usize) {
    if catch_unwind(AssertUnwindSafe(|| {
        run_assign_campaign_tarkhan_ship(npc_ptr);
    }))
    .is_err()
    {
        report_hook_panic("tarkhans.campaign");
    }
}

unsafe fn run_assign_campaign_tarkhan_ship(npc_ptr: usize) {
    if npc_ptr == 0 {
        return;
    }
    let Some(pools) = RESOLVED_POOLS.get() else {
        return;
    };
    let list = &pools.tarkhans_campaign;
    if list.is_empty() {
        return;
    }
    let idx = hge_rand_int(0, (list.len() - 1) as i32) as usize;
    let ship_first_slot = (npc_ptr + NPC_SHIP_FIRST_OFFSET) as *mut RawEscadraString;
    assign_existing_escadra_string(ship_first_slot, &list[idx].name);
}

// ---------------------------------------------------------------------------
// 5. `endgameTarkhanShipNames?` (`0x140238e70`)
//    C++ `sret` ABI (`0x140239992` / `0x1402399d2`):
//      `(RCX = uninitialized out_name: *mut RawEscadraString, EDX = group: i32) -> RAX = out_name`
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_endgame_tarkhan_ship(
    out_name: *mut RawEscadraString,
    group: i32,
) -> *mut RawEscadraString {
    match catch_unwind(AssertUnwindSafe(|| {
        run_endgame_tarkhan_ship(out_name, group)
    })) {
        Ok(ret) => ret,
        Err(_) => {
            report_hook_panic("tarkhans.endgame_khiva");
            init_uninitialized_escadra_string_cstr(out_name, c"".as_ptr())
        }
    }
}

unsafe fn run_endgame_tarkhan_ship(
    out_name: *mut RawEscadraString,
    group: i32,
) -> *mut RawEscadraString {
    if out_name.is_null() {
        return out_name;
    }
    let Some(pools) = RESOLVED_POOLS.get() else {
        return init_uninitialized_escadra_string_cstr(out_name, c"".as_ptr());
    };
    let Some(list) = (1..=4)
        .contains(&group)
        .then(|| &pools.tarkhans_khiva_groups[(group - 1) as usize])
    else {
        return init_uninitialized_escadra_string_cstr(out_name, c"".as_ptr());
    };
    if list.is_empty() {
        return init_uninitialized_escadra_string_cstr(out_name, c"".as_ptr());
    }
    let idx = hge_rand_int(0, (list.len() - 1) as i32) as usize;
    init_uninitialized_escadra_string_cstr(out_name, list[idx].c_name.as_ptr())
}

// ---------------------------------------------------------------------------
// 6. `addReinforceingShips` tier dispatch (`0x14021b96f` -> `0x14021bd59`)
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_populate_reinforcements(vec_ptr: *mut RawStringVec, tier: i32) {
    if catch_unwind(AssertUnwindSafe(|| {
        run_populate_reinforcements(vec_ptr, tier);
    }))
    .is_err()
    {
        report_hook_panic("mercs.reinforcements");
    }
}

unsafe fn run_populate_reinforcements(vec_ptr: *mut RawStringVec, tier: i32) {
    if vec_ptr.is_null() {
        return;
    }
    let Some(pools) = RESOLVED_POOLS.get() else {
        return;
    };

    match tier {
        0 => {
            let list = &pools.reinforcements_tier0;
            if list.is_empty() {
                return;
            }
            let idx = hge_rand_int(0, (list.len() - 1) as i32) as usize;
            push_game_string(vec_ptr, list[idx].c_name.as_ptr());
        }
        1 | 2 => {
            let list = &pools.reinforcements_tier1;
            if list.is_empty() {
                return;
            }
            let idx = hge_rand_int(0, (list.len() - 1) as i32) as usize;
            let chosen = &list[idx];
            push_game_string(vec_ptr, chosen.c_name.as_ptr());
            if matches!(chosen.name.as_str(), "Navarin" | "Intrepid" | "Jaguar") {
                push_game_string(vec_ptr, chosen.c_name.as_ptr());
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// 7. `spawnTradeConvoy?` (`0x140208660`)
//    Verified caller ABI (`0x1402900c3` & `0x1400a9617`):
//      `XMM0` = unused (`30.0f`), `XMM1` = `variant` (`-1.0f`),
//      `R8`   = `spawn_pos: *const Vec2`, `R9` = `escadra_name: *const c_char`
//      -> `RAX = Escadra*`
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_spawn_trade_convoy(
    _unused_xmm0: f32,
    variant: f32,
    spawn_pos: *const Vec2,
    escadra_name: *const c_char,
) -> usize {
    match catch_unwind(AssertUnwindSafe(|| {
        run_spawn_trade_convoy(variant, spawn_pos, escadra_name)
    })) {
        Ok(escadra) => escadra,
        Err(_) => {
            report_hook_panic("spawnTradeConvoy");
            0
        }
    }
}

unsafe fn run_spawn_trade_convoy(
    variant: f32,
    spawn_pos: *const Vec2,
    escadra_name: *const c_char,
) -> usize {
    let Some(pools) = RESOLVED_POOLS.get() else {
        return 0;
    };
    if pools.traders_ships.is_empty() {
        return 0;
    }

    // 1. Pick 1 prize trade ship from `traders_ships`:
    let trader_idx = hge_rand_int(0, (pools.traders_ships.len() - 1) as i32) as usize;
    let chosen_trader = &pools.traders_ships[trader_idx];
    let Some(trader_stats) = lookup_design_convoy_stats(chosen_trader.c_name.as_ptr()) else {
        return 0;
    };

    let mut names_vec = RawStringVec::zeroed();
    let mut convoy_stats = Vec::with_capacity(6);
    push_game_string(&mut names_vec, chosen_trader.c_name.as_ptr());
    convoy_stats.push(trader_stats);

    let hard_mode = is_hard_mode();

    // 2. Hardmode heavy escort check (`0x14020886a`..`0x1402089ff`):
    //    In vanilla, `iVar8 > 1` (`75%` — i.e., trader is not Pegasus/Odissey)
    //    and `RandFloat(0, 1) > 0.75` (`25%`).
    let is_light_trader = matches!(chosen_trader.name.as_str(), "Pegasus" | "Odissey");
    if hard_mode
        && !is_light_trader
        && !pools.traders_escorts_hard.is_empty()
        && hge_rand_float(0.0, 1.0) > 0.75
    {
        let h_idx = hge_rand_int(0, (pools.traders_escorts_hard.len() - 1) as i32) as usize;
        let heavy = &pools.traders_escorts_hard[h_idx];
        if let Some(h_stats) = lookup_design_convoy_stats(heavy.c_name.as_ptr()) {
            push_game_string(&mut names_vec, heavy.c_name.as_ptr());
            convoy_stats.push(h_stats);
        }
    }

    // 3. Iterative fuel-endurance escort drafting (`0x140208fe2`..`0x140209300`):
    //    Cap is 2 escorts on Normal, 4 escorts on Hard; up to 100 attempts
    //    (clamped after first accepted escort to `1..=4` like vanilla's `local_104`
    //    so convoys stay balanced!).
    let mut escorts_left: i32 = if hard_mode { 4 } else { 2 };
    let clamp_tries: i32 = if is_light_trader {
        1
    } else {
        hge_rand_int(2, 4)
    };
    let mut tries_left: i32 = 100;

    if !pools.traders_escorts.is_empty() {
        while escorts_left > 0 && tries_left > 0 {
            let e_idx = hge_rand_int(0, (pools.traders_escorts.len() - 1) as i32) as usize;
            let cand_entry = &pools.traders_escorts[e_idx];
            if let Some(cand_stats) = lookup_design_convoy_stats(cand_entry.c_name.as_ptr()) {
                if convoy_can_support_escort(&convoy_stats, cand_stats) {
                    push_game_string(&mut names_vec, cand_entry.c_name.as_ptr());
                    convoy_stats.push(cand_stats);
                    escorts_left -= 1;
                    if tries_left > clamp_tries {
                        tries_left = clamp_tries;
                    }
                }
            }
            tries_left -= 1;
        }
    }

    // 4. Instantiate `Escadra` with `role = 1` (Trade Convoy) and ensure custom
    //    trade hulls get `m_prize = 1`, `m_playable = 0` (`+0xc19`, `+0xad0`)!
    let escadra = create_escadra_from_ships(&mut names_vec, variant, 1, spawn_pos, escadra_name, 0);
    destroy_game_string_vec(&mut names_vec);

    if escadra != 0 {
        mark_first_matching_ship_as_prize(escadra, &chosen_trader.name);
    }
    escadra
}

// ---------------------------------------------------------------------------
// 8. `Fleet_BuildShopOffer` — Shipworks `TEST` combat (`0x140206950`)
//    Verified caller ABI (`EDC_TEST_FIGHT` at `0x14013df2e`):
//      `RCX` = `out_vec: *mut RawStringVec`,
//      `XMM1` = `budget: f32`,
//      `R8B` = `allow_small: u8`,
//      `R9B` = `allow_mid: u8`,
//      `[RSP+0x20]` = `allow_large: u8`,
//      `[RSP+0x28]` = `allow_carrier: u8`
// ---------------------------------------------------------------------------

unsafe extern "C" fn detour_shipworks_test_offer(
    out_vec: *mut RawStringVec,
    budget: f32,
    allow_small: u8,
    allow_mid: u8,
    allow_large: u8,
    allow_carrier: u8,
) {
    if catch_unwind(AssertUnwindSafe(|| {
        run_shipworks_test_offer(
            out_vec,
            budget,
            allow_small != 0,
            allow_mid != 0,
            allow_large != 0,
            allow_carrier != 0,
        );
    }))
    .is_err()
    {
        report_hook_panic("Fleet_BuildShopOffer");
    }
}

unsafe fn run_shipworks_test_offer(
    out_vec: *mut RawStringVec,
    budget: f32,
    allow_small: bool,
    allow_mid: bool,
    allow_large: bool,
    allow_carrier: bool,
) {
    if out_vec.is_null() {
        return;
    }
    clear_game_string_vec(out_vec);

    let Some(pools) = RESOLVED_POOLS.get() else {
        return;
    };

    let mut candidates: Vec<&PoolEntry> = Vec::new();
    let mut prices: Vec<f32> = Vec::new();

    if allow_small {
        for entry in &pools.shipworks_small {
            candidates.push(entry);
            prices.push(lookup_design_strength(entry.c_name.as_ptr()));
        }
    }
    if allow_mid {
        for entry in &pools.shipworks_mid {
            candidates.push(entry);
            prices.push(lookup_design_strength(entry.c_name.as_ptr()));
        }
    }
    if allow_large {
        for entry in &pools.shipworks_large {
            candidates.push(entry);
            prices.push(lookup_design_strength(entry.c_name.as_ptr()));
        }
    }
    if allow_carrier {
        for entry in &pools.shipworks_carrier {
            candidates.push(entry);
            prices.push(lookup_design_strength(entry.c_name.as_ptr()));
        }
    }

    // Auto-classify flat `shipworks.add` (and optional `garrisons.include_in_shipworks`)
    // entries into the 4 checkboxes using live `LIB_SHIPS` stats!
    for entry in &pools.shipworks_auto_adds {
        let Some(stats) = lookup_design_shipworks_stats(entry.c_name.as_ptr()) else {
            continue;
        };
        let bucket = classify_shipworks_bucket(stats.combat_value, stats.has_planes);
        let enabled = match bucket {
            ShipworksBucket::Small => allow_small,
            ShipworksBucket::Mid => allow_mid,
            ShipworksBucket::Large => allow_large,
            ShipworksBucket::Carrier => allow_carrier,
        };
        if enabled {
            candidates.push(entry);
            prices.push(stats.combat_value);
        }
    }

    // `Fleet_SelectShipsForBudget` (`0x140206060`) roll, including its
    // `0x140206892` fallback (`fallback_random_if_empty = true`) when the tested
    // player ship's budget is smaller than every candidate hull in the checked boxes!
    let picked = roll_spawn_ships_indices(&prices, budget, false, true, |len| rand_index(len));
    let entries = picked
        .into_iter()
        .filter_map(|index| candidates.get(index).copied());
    append_roster_names(out_vec, entries);
}
