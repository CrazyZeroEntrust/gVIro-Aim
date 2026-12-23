// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only ECS and UI state inspection for GTA VI Xbox Series build 1.0.2.1.
//! Zero game memory writes; every pointer-chasing read is fault-safe (`peek`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::gyro;
use crate::remap::GameCtx;

/// Title PE `TimeDateStamp` in build 1.0.2.1.
pub const BUILD_TIMESTAMP: u32 = 1_794_606_036;
pub const MIN_IMAGE_SIZE: usize = 0x0ABB_EF50;

pub const ENGINE_TIME_MS: usize = 0x0abb_ef40;
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const EXTRA_PAUSE: usize = 0x0745_3ed0;
const UI_MODAL_MGR: usize = 0x09e2_4df8;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;
const HUD_QUICK_SELECT: u32 = 0x2c79_0e9c;
const HUD_PAUSE_MENU: u32 = 0x01c4_6ad2;
const HUD_SHOP_MENU: u32 = 0x4ce0_2008;

const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_TYPE_PED: u8 = 3;
const INVALID_HANDLE_IDX: u32 = 0x0001_ffff;

const PED_COMP_STRIDE: usize = 0x0abb_eecc;
const PED_COMP_MAP: usize = 0x0abb_eed8;
const PED_COMP_POOLS: usize = 0x0abb_eee8;
const PED_COMP_VEH_ALT: usize = 0x46;
const PED_COMP_VEHICLE: usize = 0x47;
const PED_COMP_WEAPON_EQUIP: usize = 0x19;
const PED_IN_VEHICLE_BIT: u32 = 0x20;
const WEAPON_UNARMED: u32 = 0xa271_9263;
const PED_POOL: usize = 0x0abb_6918;
const ENTITY_POOL_PED: usize = 0x0abb_e7d8;
const GLOBAL_COMP_REGISTRY: usize = 0x0abb_f3b0;
const GLOBAL_COMP_REG_STRIDE: usize = 0x238;
const VEH_SEAT_COMP_SLOT_OFF: usize = 0x77;

const VEH_COMP_STRIDE: usize = 0x0abb_dfe4;
const VEH_COMP_MAP: usize = 0x0abb_dff0;
const VEH_COMP_POOLS: usize = 0x0abb_e000;
const VEH_COMP_TAGS: usize = 0x0d;
const VEH_TAGS_BITSET_OFF: u64 = 0x680;
const VEH_TAG_MGR: usize = 0x0856_6280;
const VEH_TAG_WHEELCHAIR: u32 = 0xb9c8_d333;

static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);

pub fn set_title_base(base: usize) {
    TITLE_BASE.store(base, Ordering::Release);
    gyro::set_weapon_detection_ready(base != 0);
}

pub fn title_base() -> usize {
    TITLE_BASE.load(Ordering::Acquire)
}

#[inline]
pub fn ptr_ok(addr: u64) -> bool {
    addr >= 0x1_0000 && addr < 0x0000_7fff_ffff_0000 && (addr & 0x07) == 0
}

#[inline]
fn ptr_ok_u16(addr: u64) -> bool {
    addr >= 0x1_0000 && addr < 0x0000_7fff_ffff_0000 && (addr & 0x01) == 0
}

/// Checks whether the title's mapped image reports a foreground game window
/// and none of the pause, frontend, modal, or radial-wheel overlays are active.
pub fn camera_active() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0u32;
    // SAFETY: queries foreground window into a local u32.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) };
    if pid != std::process::id() {
        return false;
    }
    !world_blocked()
}

/// Reads a `T` from game memory without ever faulting: memory the game frees or
/// unmaps between our pointer checks and the read gives `None` instead of
/// crashing the whole process (these reads run on our own background thread,
/// racing the game).
#[inline]
fn peek<T: Copy>(addr: u64) -> Option<T> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if !(0x1_0000..0x0000_7fff_ffff_0000).contains(&addr) {
        return None;
    }
    let mut out = std::mem::MaybeUninit::<T>::uninit();
    let mut read = 0usize;
    // SAFETY: ReadProcessMemory copies into `out` or fails; it never faults.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            addr as *const std::ffi::c_void,
            out.as_mut_ptr().cast(),
            size_of::<T>(),
            &mut read,
        )
    };
    // SAFETY: fully written when the call succeeded with the whole size.
    (ok != 0 && read == size_of::<T>()).then(|| unsafe { out.assume_init() })
}

#[inline]
fn peek_ptr(addr: u64) -> Option<u64> {
    peek::<u64>(addr).filter(|&p| ptr_ok(p))
}

/// Reads a value at an offset into the verified title image.
#[inline]
fn image<T: Copy>(base: usize, rva: usize) -> Option<T> {
    peek((base + rva) as u64)
}

pub fn world_blocked() -> bool {
    let base = title_base();
    if base == 0 {
        return false;
    }
    blocked_in(base, weapon_wheel_open_in(base))
}

/// `world_blocked` with the weapon wheel's visibility already read.
fn blocked_in(base: usize, wheel: bool) -> bool {
    if wheel {
        return true;
    }
    let flag = |rva: usize| image::<u8>(base, rva).is_none_or(|b| b != 0);
    if flag(UI_FRONTEND_ACTIVE)
        || flag(USER_PAUSE)
        || flag(MENU_PAUSE)
        || flag(SYS_PAUSE)
        || image::<u64>(base, LOCAL_PLAYER).is_none_or(|p| p == 0)
        || image::<u32>(base, EXTRA_PAUSE).is_none_or(|v| v != 0)
    {
        return true;
    }
    if let Some(modal) = image::<u64>(base, UI_MODAL_MGR).filter(|&m| ptr_ok(m))
        && peek::<u32>(modal + 0x14).is_some_and(|v| v != 0)
    {
        return true;
    }
    if let Some((entries, count)) = hud_table(base) {
        let vis = |hash| hud_comp_visible(base, entries, count, hash).unwrap_or(false);
        if vis(HUD_PAUSE_MENU) || vis(HUD_SHOP_MENU) {
            return true;
        }
    }
    false
}

/// Refreshes global gyro context and returns `(in_driving_seat, blocked)`.
pub fn refresh_context() -> (bool, bool) {
    let base = title_base();
    if base == 0 {
        return (false, false);
    }
    // Read everything first and publish afterwards: the wheel is read once, so
    // it can't be "blocked" and yet not a wheel, and the remap layer gets the
    // whole context in one store.
    let wheel = weapon_wheel_open_in(base);
    let blocked = blocked_in(base, wheel);
    let seat = in_driving_seat_in(base).unwrap_or(false);
    let driving = seat && !blocked;
    let radio = !blocked && radio_open_in(base);
    gyro::set_world_paused(blocked);
    gyro::set_driving_seat(driving);
    gyro::set_weapon_held(!blocked && holding_weapon_in(base).unwrap_or(false));
    gyro::set_game_ctx(GameCtx::from_state(seat, driving, blocked, radio, wheel));
    (driving, blocked)
}

pub fn engine_time_ms() -> u32 {
    let base = title_base();
    if base == 0 {
        return 0;
    }
    image::<u32>(base, ENGINE_TIME_MS).unwrap_or(0)
}

fn hud_table(base: usize) -> Option<(u64, usize)> {
    let mgr = peek_ptr((base + UI_HUD_MGR) as u64)?;
    let entries = peek::<u64>(mgr + 0x20)?;
    let count = usize::from(peek::<u16>(mgr + 0x28)?);
    ((1..=4096).contains(&count) && ptr_ok(entries)).then_some((entries, count))
}

fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> Option<bool> {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        match peek::<u32>(entry)?.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                let comp = peek_ptr(entry + 8)?;
                return comp_visible(base, comp);
            }
        }
    }
    None
}

/// Visibility of one HUD component (`None` when it is not a standard-state one).
fn comp_visible(base: usize, comp: u64) -> Option<bool> {
    let vtbl = peek_ptr(comp)?;
    if peek::<u64>(vtbl + 0x28)? != (base + HUD_STD_STATE_VFN) as u64 {
        return None;
    }
    if peek::<u8>(comp + 0x3a)? != 2 || peek::<u16>(comp + 0x38)? != 0 {
        return Some(false);
    }
    let vis = peek::<u32>(comp + 0x34)?;
    Some((vis & 2) != 0 || (vis & 1) == 0)
}

static RADIO_HASH: AtomicU32 = AtomicU32::new(0);
static PROBE_HUD: AtomicBool = AtomicBool::new(false);
static HUD_SNAPSHOT: LazyLock<Mutex<HashMap<u32, bool>>> = LazyLock::new(Mutex::default);

/// Applies `radio_hud` / `probe_hud` from `GyroRemap.ini`.
pub fn configure_hud(radio_hash: Option<u32>, probe: bool) {
    let new = radio_hash.unwrap_or(0);
    if RADIO_HASH.swap(new, Ordering::AcqRel) != new {
        tracing::info!(radio_hud = format_args!("{new:#010x}"), "GyroAim radio wheel HUD id set");
    }
    if PROBE_HUD.swap(probe, Ordering::AcqRel) != probe {
        tracing::info!(probe, "GyroAim HUD probe toggled");
        HUD_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

fn weapon_wheel_open_in(base: usize) -> bool {
    hud_table(base)
        .and_then(|(entries, count)| hud_comp_visible(base, entries, count, HUD_QUICK_SELECT))
        .unwrap_or(false)
}

fn radio_open_in(base: usize) -> bool {
    let hash = RADIO_HASH.load(Ordering::Acquire);
    if hash == 0 {
        return false;
    }
    hud_table(base)
        .and_then(|(entries, count)| hud_comp_visible(base, entries, count, hash))
        .unwrap_or(false)
}

/// When `probe_hud` is on, logs every HUD component whose visibility changed
/// since the last call, as `HUD component 0x.... visible=true|false`. Open the
/// radio wheel and look for the id that flips with it.
pub fn probe_hud_changes() {
    if !PROBE_HUD.load(Ordering::Acquire) {
        return;
    }
    let base = title_base();
    let Some((entries, count)) = (base != 0).then(|| hud_table(base)).flatten() else {
        return;
    };
    let mut snap = HUD_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    for i in 0..count {
        let entry = entries + (i * 16) as u64;
        let (Some(hash), Some(comp)) = (peek::<u32>(entry), peek_ptr(entry + 8)) else {
            continue;
        };
        let Some(vis) = comp_visible(base, comp) else {
            continue;
        };
        if let Some(prev) = snap.insert(hash, vis)
            && prev != vis
        {
            tracing::info!("GyroAim HUD component {hash:#010x} visible={vis}");
        }
    }
}

fn ecs_slot_with_size(ent_idx: usize, stride: usize, map: u64, pools: u64, comp_id: usize) -> Option<(u64, u64)> {
    if ent_idx >= 0x1_0000
        || stride == 0
        || stride > 0x400
        || comp_id >= stride
        || !ptr_ok_u16(map)
        || !ptr_ok(pools)
    {
        return None;
    }
    let slot = peek::<u16>(map + ((ent_idx * stride + comp_id) * 2) as u64)?;
    if slot == 0xffff {
        return None;
    }
    let pool_base = peek::<u64>(pools + (comp_id * 16) as u64)?;
    let elem_size = peek::<u64>(pools + (comp_id * 16 + 8) as u64)?;
    if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
        return None;
    }
    let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
    ptr_ok(comp).then_some((comp, elem_size))
}

fn ped_comp_with_size(base: usize, ped_handle: u32, comp_id: usize) -> Option<(u64, u64)> {
    if (ped_handle & 0x003e_0000) != 0x0006_0000 {
        return None;
    }
    let stride = image::<u32>(base, PED_COMP_STRIDE)? as usize;
    let map = image::<u64>(base, PED_COMP_MAP)?;
    let pools = image::<u64>(base, PED_COMP_POOLS)?;
    ecs_slot_with_size((ped_handle & INVALID_HANDLE_IDX) as usize, stride, map, pools, comp_id)
}

fn ped_from_pool_ref(base: usize, ped_ref: u32) -> Option<u64> {
    let idx = ped_ref & INVALID_HANDLE_IDX;
    if idx == INVALID_HANDLE_IDX {
        return None;
    }
    let pool = peek_ptr((base + PED_POOL) as u64).or_else(|| peek_ptr((base + ENTITY_POOL_PED) as u64))?;
    let storage = peek::<u64>(pool)?;
    let elem_size = u64::from(peek::<u32>(pool + 0x08)?);
    let flags_ptr = peek::<u64>(pool + 0x28)?;
    let occ_mask = peek::<u32>(pool + 0x30)?;
    if !ptr_ok(storage) || !ptr_ok(flags_ptr) || occ_mask == 0 || !(1..=0x4_0000).contains(&elem_size) {
        return None;
    }
    let flag = peek::<u32>(flags_ptr + u64::from(idx) * 4)?;
    if (flag & occ_mask) != occ_mask || (flag & 0x07fe_0000) != (ped_ref & 0xfffe_0000) {
        return None;
    }
    let ped = storage.checked_add(u64::from(idx).checked_mul(elem_size)?)?;
    (ptr_ok(ped) && peek::<u8>(ped + 0x30)? == ENTITY_TYPE_PED).then_some(ped)
}

fn is_vehicle(veh: u64) -> bool {
    ptr_ok(veh) && peek::<u8>(veh + 0x30) == Some(ENTITY_TYPE_VEHICLE)
}

fn vehicle_ped_is_in(base: usize, player: u64, ped_handle: u32) -> Option<u64> {
    if peek::<u8>(player + 0x30)? != ENTITY_TYPE_PED {
        return None;
    }
    if let Some((comp, _)) = ped_comp_with_size(base, ped_handle, PED_COMP_VEHICLE)
        && let (Some(flags), Some(veh)) = (peek::<u32>(comp + 0x10), peek::<u64>(comp + 0x898))
        && flags & PED_IN_VEHICLE_BIT != 0
        && is_vehicle(veh)
    {
        return Some(veh);
    }
    if let Some((comp, _)) = ped_comp_with_size(base, ped_handle, PED_COMP_VEH_ALT)
        && peek::<u8>(comp + 0xdb2).is_some_and(|b| b & 1 != 0)
        && let Some(veh) = peek::<u64>(comp + 0xda0)
        && is_vehicle(veh)
    {
        return Some(veh);
    }
    None
}

fn is_driver_of(base: usize, veh: u64, player: u64) -> Option<bool> {
    let veh_handle = peek::<u32>(veh + 0x9c)?;
    if (veh_handle & 0x003e_0000) != 0x0004_0000 {
        return Some(false);
    }
    let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
    let type_idx = ((veh_handle >> 17) & 0x1f) as usize;
    let reg = (base + GLOBAL_COMP_REGISTRY + type_idx * GLOBAL_COMP_REG_STRIDE) as u64;
    let stride = peek::<u32>(reg + 0x14)? as usize;
    let comp_slot = usize::from(peek::<u8>(reg + VEH_SEAT_COMP_SLOT_OFF as u64)?);
    if comp_slot == 0xff {
        return Some(false);
    }
    let map = peek::<u64>(reg + 0x20)?;
    let pools = peek::<u64>(reg + 0x30)?;
    let (seat_comp, _) = ecs_slot_with_size(ent_idx, stride, map, pools, comp_slot)?;
    let seat_mgr = seat_comp + 0x40;
    let driver_seat = u64::from(peek::<u8>(seat_mgr)?);
    if driver_seat > 0x0f {
        return Some(false);
    }
    let ped_ref = peek::<u32>(seat_mgr + 0x44 + driver_seat * 4)?;
    Some(ped_from_pool_ref(base, ped_ref) == Some(player))
}

fn is_wheelchair_veh(base: usize, veh: u64) -> Option<bool> {
    let veh = veh & !0x0f;
    if !ptr_ok(veh) {
        return Some(false);
    }
    let veh_handle = peek::<u32>(veh + 0x9c)?;
    if (veh_handle & 0x003e_0000) != 0x0004_0000 {
        return Some(false);
    }
    let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
    let stride = image::<u32>(base, VEH_COMP_STRIDE)? as usize;
    let map = image::<u64>(base, VEH_COMP_MAP)?;
    let pools = image::<u64>(base, VEH_COMP_POOLS)?;
    let (comp, elem_size) = ecs_slot_with_size(ent_idx, stride, map, pools, VEH_COMP_TAGS)?;
    let mgr = peek_ptr((base + VEH_TAG_MGR) as u64)?;
    let table = peek::<u64>(mgr + 0x10)?;
    let limit = peek::<i32>(mgr + 0x3c)?;
    if !ptr_ok(table) || limit <= 0 {
        return Some(false);
    }
    let count = peek::<u32>(table + 0x14)?;
    let hashes = peek::<u64>(table + 0x18)?;
    if count == 0 || count > 8192 || !ptr_ok(hashes) {
        return Some(false);
    }
    let max_bits = (limit as u32).min(4096);
    let mut bit = None;
    for i in 0..count {
        if peek::<u32>(hashes + u64::from(i) * 4)? == VEH_TAG_WHEELCHAIR {
            bit = Some(i);
            break;
        }
    }
    let Some(bit) = bit.filter(|&b| b < max_bits) else {
        return Some(false);
    };
    let word_off = VEH_TAGS_BITSET_OFF + u64::from(bit >> 5) * 4;
    if word_off.checked_add(4).is_none_or(|end| end > elem_size) {
        return Some(false);
    }
    let word = peek::<u32>(comp + word_off)?;
    Some((word >> (bit & 31)) & 1 != 0)
}

fn in_driving_seat_in(base: usize) -> Option<bool> {
    let player = peek_ptr((base + LOCAL_PLAYER) as u64)?;
    let handle = peek::<u32>(player + 0x9c)?;
    let Some(veh) = vehicle_ped_is_in(base, player, handle) else {
        return Some(false);
    };
    // Wheelchairs count as passenger seats; if that can't be read, assume not.
    Some(is_driver_of(base, veh, player)? && !is_wheelchair_veh(base, veh).unwrap_or(false))
}

fn holding_weapon_in(base: usize) -> Option<bool> {
    let player = peek_ptr((base + LOCAL_PLAYER) as u64)?;
    if peek::<u8>(player + 0x30)? != ENTITY_TYPE_PED {
        return Some(false);
    }
    let ped_handle = peek::<u32>(player + 0x9c)?;
    let (comp, elem_size) = ped_comp_with_size(base, ped_handle, PED_COMP_WEAPON_EQUIP)?;
    if elem_size < 0x98 {
        return Some(false);
    }
    let slot = peek_ptr(comp + 0x90)?;
    let obj = peek_ptr(slot + 0x20)?;
    let item = peek_ptr(obj + 0x28)?;
    let hash = peek::<u32>(item + 0x20)?;
    if hash == 0 || hash == WEAPON_UNARMED {
        return Some(false);
    }
    let unarmed_flag = peek_ptr(item + 0x10)
        .and_then(|cwi| peek::<u8>(cwi + 0x351))
        .is_some_and(|b| b & 0x80 != 0);
    Some(!unarmed_flag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};

    #[test]
    fn peek_reads_live_memory_and_survives_freed_memory() {
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            assert!(!page.is_null());
            page.cast::<u64>().write(0x1234_5678_9abc_def0);
            let addr = page as u64;
            assert_eq!(peek::<u64>(addr), Some(0x1234_5678_9abc_def0));
            VirtualFree(page, 0, MEM_RELEASE);
            // A raw read here would crash the game; peek just reports failure.
            assert_eq!(peek::<u64>(addr), None);
            assert_eq!(peek::<u8>(0), None);
        }
    }
}
