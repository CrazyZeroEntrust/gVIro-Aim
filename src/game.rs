// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only ECS and UI state inspection for GTA VI Xbox Series build 1.0.2.1.
//! Zero game memory writes.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::gyro;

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
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const VEH_MODEL_TYPE_OFF: u64 = 0x1dc;
const VEH_TYPE_AIRCRAFT_MASK: u32 = 0x62;
const VEH_TYPE_BOAT_MASK: u32 = 0x0e00;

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
    if pid != std::process::id() || crate::menu::is_focused() {
        return false;
    }
    !world_blocked()
}

pub fn world_blocked() -> bool {
    let base = title_base();
    if base == 0 {
        return false;
    }
    // SAFETY: `TITLE_BASE` is only set for verified build 1.0.2.1.
    unsafe {
        let byte = |rva: usize| *((base + rva) as *const u8);
        if byte(UI_FRONTEND_ACTIVE) != 0
            || byte(USER_PAUSE) != 0
            || byte(MENU_PAUSE) != 0
            || byte(SYS_PAUSE) != 0
            || ((base + LOCAL_PLAYER) as *const u64).read_unaligned() == 0
            || ((base + EXTRA_PAUSE) as *const u32).read_unaligned() != 0
        {
            return true;
        }
        let modal = ((base + UI_MODAL_MGR) as *const u64).read_unaligned();
        if ptr_ok(modal) && ((modal + 0x14) as *const u32).read_unaligned() != 0 {
            return true;
        }
        if let Some((entries, count)) = hud_table(base) {
            let vis = |hash| hud_comp_visible(base, entries, count, hash).unwrap_or(false);
            if vis(HUD_PAUSE_MENU) || vis(HUD_SHOP_MENU) || vis(HUD_QUICK_SELECT) {
                return true;
            }
        }
        false
    }
}

/// Refreshes global gyro context and returns `(in_driving_seat, blocked)`.
pub fn refresh_context() -> (bool, bool) {
    let base = title_base();
    if base == 0 {
        return (false, false);
    }
    let blocked = world_blocked();
    gyro::set_world_paused(blocked);
    if blocked {
        gyro::set_driving_seat(false);
        gyro::set_weapon_held(false);
        return (false, true);
    }
    // SAFETY: `TITLE_BASE` is only set for verified build 1.0.2.1; all pointers checked.
    let driving = unsafe {
        let d = in_driving_seat_in(base);
        gyro::set_driving_seat(d);
        gyro::set_weapon_held(holding_weapon_in(base));
        d
    };
    (driving, false)
}

pub fn engine_time_ms() -> u32 {
    let base = title_base();
    if base == 0 {
        return 0;
    }
    // SAFETY: `ENGINE_TIME_MS` lies inside the mapped 1.0.2.1 image.
    unsafe { ((base + ENGINE_TIME_MS) as *const u32).read_unaligned() }
}

unsafe fn hud_table(base: usize) -> Option<(u64, usize)> {
    unsafe {
        let mgr = ((base + UI_HUD_MGR) as *const u64).read_unaligned();
        if !ptr_ok(mgr) {
            return None;
        }
        let entries = ((mgr + 0x20) as *const u64).read_unaligned();
        let count = ((mgr + 0x28) as *const u16).read_unaligned() as usize;
        ((1..=4096).contains(&count) && ptr_ok(entries)).then_some((entries, count))
    }
}

unsafe fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> Option<bool> {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        let entry_hash = unsafe { (entry as *const u32).read_unaligned() };
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => unsafe {
                let comp = ((entry + 8) as *const u64).read_unaligned();
                if !ptr_ok(comp) {
                    return None;
                }
                let vtbl = (comp as *const u64).read_unaligned();
                if !ptr_ok(vtbl)
                    || ((vtbl + 0x28) as *const u64).read_unaligned() != (base + HUD_STD_STATE_VFN) as u64
                {
                    return None;
                }
                if ((comp + 0x3a) as *const u8).read() != 2 || ((comp + 0x38) as *const u16).read_unaligned() != 0 {
                    return Some(false);
                }
                let vis = ((comp + 0x34) as *const u32).read_unaligned();
                return Some((vis & 2) != 0 || (vis & 1) == 0);
            },
        }
    }
    None
}

unsafe fn ecs_slot_with_size(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<(u64, u64)> {
    if ent_idx >= 0x1_0000
        || stride == 0
        || stride > 0x400
        || comp_id >= stride
        || !ptr_ok_u16(map)
        || !ptr_ok(pools)
    {
        return None;
    }
    unsafe {
        let slot = (map as *const u16).add(ent_idx * stride + comp_id).read_unaligned();
        if slot == 0xffff {
            return None;
        }
        let pool_base = ((pools + (comp_id * 16) as u64) as *const u64).read_unaligned();
        let elem_size = ((pools + (comp_id * 16 + 8) as u64) as *const u64).read_unaligned();
        if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
            return None;
        }
        let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
        ptr_ok(comp).then_some((comp, elem_size))
    }
}

unsafe fn ped_comp_with_size(base: usize, ped_handle: u32, comp_id: usize) -> Option<(u64, u64)> {
    if (ped_handle & 0x003e_0000) != 0x0006_0000 {
        return None;
    }
    unsafe {
        let stride = ((base + PED_COMP_STRIDE) as *const u32).read_unaligned() as usize;
        let map = ((base + PED_COMP_MAP) as *const u64).read_unaligned();
        let pools = ((base + PED_COMP_POOLS) as *const u64).read_unaligned();
        ecs_slot_with_size((ped_handle & INVALID_HANDLE_IDX) as usize, stride, map, pools, comp_id)
    }
}

unsafe fn ped_from_pool_ref(base: usize, ped_ref: u32) -> Option<u64> {
    let idx = ped_ref & INVALID_HANDLE_IDX;
    if idx == INVALID_HANDLE_IDX {
        return None;
    }
    unsafe {
        let mut pool = ((base + PED_POOL) as *const u64).read_unaligned();
        if !ptr_ok(pool) {
            pool = ((base + ENTITY_POOL_PED) as *const u64).read_unaligned();
        }
        if !ptr_ok(pool) {
            return None;
        }
        let storage = (pool as *const u64).read_unaligned();
        let elem_size = u64::from(((pool + 0x08) as *const u32).read_unaligned());
        let flags_ptr = ((pool + 0x28) as *const u64).read_unaligned();
        let occ_mask = ((pool + 0x30) as *const u32).read_unaligned();
        if !ptr_ok(storage)
            || !ptr_ok(flags_ptr)
            || occ_mask == 0
            || !(1..=0x4_0000).contains(&elem_size)
        {
            return None;
        }
        let flag = ((flags_ptr + u64::from(idx) * 4) as *const u32).read_unaligned();
        if (flag & occ_mask) != occ_mask || (flag & 0x07fe_0000) != (ped_ref & 0xfffe_0000) {
            return None;
        }
        let ped = storage.checked_add(u64::from(idx).checked_mul(elem_size)?)?;
        (ptr_ok(ped) && ((ped + 0x30) as *const u8).read() == ENTITY_TYPE_PED).then_some(ped)
    }
}

unsafe fn vehicle_ped_is_in(base: usize, player: u64, ped_handle: u32) -> Option<u64> {
    unsafe {
        if ((player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return None;
        }
        if let Some((comp, _)) = ped_comp_with_size(base, ped_handle, PED_COMP_VEHICLE) {
            let flags = ((comp + 0x10) as *const u32).read_unaligned();
            let veh = ((comp + 0x898) as *const u64).read_unaligned();
            if flags & PED_IN_VEHICLE_BIT != 0
                && ptr_ok(veh)
                && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE
            {
                return Some(veh);
            }
        }
        if let Some((comp, _)) = ped_comp_with_size(base, ped_handle, PED_COMP_VEH_ALT)
            && ((comp + 0xdb2) as *const u8).read() & 1 != 0
        {
            let veh = ((comp + 0xda0) as *const u64).read_unaligned();
            if ptr_ok(veh) && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE {
                return Some(veh);
            }
        }
        None
    }
}

unsafe fn is_driver_of(base: usize, veh: u64, player: u64) -> bool {
    unsafe {
        let veh_handle = ((veh + 0x9c) as *const u32).read_unaligned();
        if (veh_handle & 0x003e_0000) != 0x0004_0000 {
            return false;
        }
        let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
        let type_idx = ((veh_handle >> 17) & 0x1f) as usize;
        let reg = base + GLOBAL_COMP_REGISTRY + type_idx * GLOBAL_COMP_REG_STRIDE;
        let stride = ((reg + 0x14) as *const u32).read_unaligned() as usize;
        let comp_slot = ((reg + VEH_SEAT_COMP_SLOT_OFF) as *const u8).read() as usize;
        if comp_slot == 0xff {
            return false;
        }
        let map = ((reg + 0x20) as *const u64).read_unaligned();
        let pools = ((reg + 0x30) as *const u64).read_unaligned();
        let Some((seat_comp, _)) = ecs_slot_with_size(ent_idx, stride, map, pools, comp_slot) else {
            return false;
        };
        let seat_mgr = seat_comp + 0x40;
        let driver_seat = (seat_mgr as *const u8).read() as usize;
        if driver_seat > 0x0f {
            return false;
        }
        let ped_ref = ((seat_mgr + 0x44 + (driver_seat * 4) as u64) as *const u32).read_unaligned();
        ped_from_pool_ref(base, ped_ref) == Some(player)
    }
}

unsafe fn is_wheelchair_veh(base: usize, veh: u64) -> bool {
    let veh = veh & !0x0f;
    if !ptr_ok(veh) {
        return false;
    }
    unsafe {
        let veh_handle = ((veh + 0x9c) as *const u32).read_unaligned();
        if (veh_handle & 0x003e_0000) != 0x0004_0000 {
            return false;
        }
        let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
        let stride = ((base + VEH_COMP_STRIDE) as *const u32).read_unaligned() as usize;
        let map = ((base + VEH_COMP_MAP) as *const u64).read_unaligned();
        let pools = ((base + VEH_COMP_POOLS) as *const u64).read_unaligned();
        let Some((comp, elem_size)) = ecs_slot_with_size(ent_idx, stride, map, pools, VEH_COMP_TAGS) else {
            return false;
        };
        let mgr = ((base + VEH_TAG_MGR) as *const u64).read_unaligned();
        if !ptr_ok(mgr) {
            return false;
        }
        let table = ((mgr + 0x10) as *const u64).read_unaligned();
        let limit = ((mgr + 0x3c) as *const i32).read_unaligned();
        if !ptr_ok(table) || limit <= 0 {
            return false;
        }
        let count = ((table + 0x14) as *const u32).read_unaligned();
        let hashes = ((table + 0x18) as *const u64).read_unaligned();
        if count == 0 || count > 8192 || !ptr_ok(hashes) {
            return false;
        }
        let max_bits = (limit as u32).min(4096);
        let Some(bit) = (0..count).find(|&i| {
            ((hashes + u64::from(i) * 4) as *const u32).read_unaligned() == VEH_TAG_WHEELCHAIR
        }) else {
            return false;
        };
        if bit >= max_bits {
            return false;
        }
        let word_off = VEH_TAGS_BITSET_OFF + u64::from(bit >> 5) * 4;
        if word_off.checked_add(4).is_none_or(|end| end > elem_size) {
            return false;
        }
        let word = ((comp + word_off) as *const u32).read_unaligned();
        (word >> (bit & 31)) & 1 != 0
    }
}

unsafe fn in_driving_seat_in(base: usize) -> bool {
    unsafe {
        let player = ((base + LOCAL_PLAYER) as *const u64).read_unaligned();
        if !ptr_ok(player) {
            return false;
        }
        let handle = ((player + 0x9c) as *const u32).read_unaligned();
        let Some(veh) = vehicle_ped_is_in(base, player, handle) else {
            return false;
        };
        if !is_driver_of(base, veh, player) || is_wheelchair_veh(base, veh) {
            return false;
        }
        let model = ((veh + 0x20) as *const u64).read_unaligned();
        if ptr_ok(model) && (((model + 0x99) as *const u8).read() & MODEL_TYPE_MASK) == MODEL_TYPE_VEHICLE {
            let vt = ((model + VEH_MODEL_TYPE_OFF) as *const u32).read_unaligned();
            let _ = (VEH_TYPE_AIRCRAFT_MASK, VEH_TYPE_BOAT_MASK, vt);
        }
        true
    }
}

unsafe fn holding_weapon_in(base: usize) -> bool {
    unsafe {
        let player = ((base + LOCAL_PLAYER) as *const u64).read_unaligned();
        if !ptr_ok(player) || ((player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return false;
        }
        let ped_handle = ((player + 0x9c) as *const u32).read_unaligned();
        let Some((comp, elem_size)) = ped_comp_with_size(base, ped_handle, PED_COMP_WEAPON_EQUIP) else {
            return false;
        };
        if elem_size < 0x98 {
            return false;
        }
        let slot = ((comp + 0x90) as *const u64).read_unaligned();
        if !ptr_ok(slot) {
            return false;
        }
        let obj = ((slot + 0x20) as *const u64).read_unaligned();
        if !ptr_ok(obj) {
            return false;
        }
        let item = ((obj + 0x28) as *const u64).read_unaligned();
        if !ptr_ok(item) {
            return false;
        }
        let hash = ((item + 0x20) as *const u32).read_unaligned();
        if hash == 0 || hash == WEAPON_UNARMED {
            return false;
        }
        let cwi = ((item + 0x10) as *const u64).read_unaligned();
        let unarmed_flag = ptr_ok(cwi) && (((cwi + 0x351) as *const u8).read() & 0x80) != 0;
        !unarmed_flag
    }
}
