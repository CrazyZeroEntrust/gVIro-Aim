// SPDX-License-Identifier: GPL-3.0-or-later
//! Locates GTA VI build 1.0.2.1's mapped image and installs an ABI-safe
//! return-address detour on `look_pull` (`0x00e4_e3d0`) via MinHook.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use minhook::MinHook;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_IMAGE, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
};
use windows_sys::w;

use crate::{game, hid, sdl};

const LOOK_PULL_RVA: usize = 0x00e4_e3d0;
const LOOK_PULL_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
const STALE_US: u64 = 100_000;

static ORIG_LOOK_PULL: AtomicUsize = AtomicUsize::new(0);
static START_TIME: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static HOOK_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static FIRST_TICK_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn status_label() -> &'static str {
    match HOOK_STATE.load(Ordering::Acquire) {
        1 => "OK",
        2 => "Failed",
        _ => "Waiting...",
    }
}

thread_local! {
    static CALL_STACK: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
}

#[derive(Default)]
struct GyroLatch {
    block: usize,
    us: u64,
    ms: u32,
    angle: [f32; 2],
}

static LATCH: Mutex<GyroLatch> = Mutex::new(GyroLatch {
    block: 0,
    us: 0,
    ms: 0,
    angle: [0.0; 2],
});

fn now_us() -> u64 {
    START_TIME.get_or_init(Instant::now).elapsed().as_micros() as u64
}

#[inline]
fn same_tick(last_us: u64, now: u64, last_ms: u32, engine_ms: u32) -> bool {
    let dt = now.saturating_sub(last_us);
    dt < 1_500 || (engine_ms != 0 && engine_ms == last_ms && dt < 50_000)
}

unsafe extern "C" fn on_look_enter(block: u64, ret_addr: u64) -> u64 {
    if !game::ptr_ok(block) {
        return ret_addr;
    }
    CALL_STACK.with(|s| s.borrow_mut().push((block, ret_addr)));
    look_pull_after as *const () as usize as u64
}

unsafe extern "C" fn on_look_return() -> u64 {
    let Some((block, ret_addr)) = CALL_STACK.with(|s| s.borrow_mut().pop()) else {
        return 0;
    };
    let _ = std::panic::catch_unwind(|| {
        apply_gyro(block);
    });
    ret_addr
}

fn apply_gyro(block: u64) {
    if !FIRST_TICK_LOGGED.swap(true, Ordering::AcqRel) {
        tracing::info!("GyroAim look_pull hook fired (camera loop active)");
    }
    let block_locked = unsafe {
        let count = (block as *const u8).add(0x34c).cast::<u32>().read_unaligned();
        let s20 = (block as *const u8).add(0x20).cast::<f32>().read_unaligned();
        let s24 = (block as *const u8).add(0x24).cast::<f32>().read_unaligned();
        let s30 = (block as *const u8).add(0x30).cast::<f32>().read_unaligned();
        let s34 = (block as *const u8).add(0x34).cast::<f32>().read_unaligned();
        count == 0 || (s20 == 0.0 && s24 == 0.0) || (s30 == 0.0 && s34 == 0.0)
    };
    let now = now_us();
    let engine_ms = game::engine_time_ms();
    let active = !block_locked && game::camera_active();

    let [gx, gy] = {
        let mut latch = LATCH.lock().unwrap_or_else(|e| e.into_inner());
        if active && latch.block != 0 && latch.block != block as usize && same_tick(latch.us, now, latch.ms, engine_ms) {
            latch.angle
        } else {
            let h = hid::take_gyro();
            let s = sdl::take_gyro();
            let angle = if h[0] != 0.0 || h[1] != 0.0 { h } else { s };
            latch.angle = if active && latch.block != 0 && now.saturating_sub(latch.us) <= STALE_US {
                angle
            } else {
                [0.0; 2]
            };
            latch.block = if active { block as usize } else { 0 };
            latch.us = now;
            latch.ms = engine_ms;
            latch.angle
        }
    };
    if gx == 0.0 && gy == 0.0 {
        return;
    }
    unsafe {
        let zoom = |at: usize| {
            let z = (block as *const u8).add(at).cast::<f32>().read_unaligned();
            if z.is_finite() && (0.02..=2.0).contains(&z) { z } else { 1.0 }
        };
        let dh = -gx * zoom(0x30);
        let dp = gy * zoom(0x34);
        let heading = (block as *mut u8).cast::<f32>();
        let pitch = (block as *mut u8).add(0x04).cast::<f32>();
        let (h, p) = (heading.read_unaligned(), pitch.read_unaligned());
        heading.write_unaligned(if h.is_finite() { h + dh } else { dh });
        pitch.write_unaligned(if p.is_finite() { p + dp } else { dp });
        (block as *mut u8).add(0x8c).cast::<f32>().write_unaligned(1.0);
        (block as *mut u8).add(0x90).cast::<u32>().write_unaligned(engine_ms);
        (block as *mut u8).add(0x94).write(1);
    }
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".global look_pull_detour",
    "look_pull_detour:",
    // Preserve volatile integer + XMM argument registers (rcx, rdx, r8, r9, xmm0..xmm3).
    "sub rsp, 0x68",
    "mov [rsp+0x20], rcx",
    "mov [rsp+0x28], rdx",
    "mov [rsp+0x30], r8",
    "mov [rsp+0x38], r9",
    "movdqu [rsp+0x40], xmm0",
    "movdqu [rsp+0x50], xmm1",
    "mov rdx, [rsp+0x68]", // caller return address
    // rcx already holds LookInputBlock*
    "sub rsp, 0x20",
    "movdqu [rsp+0x00], xmm2",
    "movdqu [rsp+0x10], xmm3",
    "sub rsp, 0x20",
    "call {enter}",
    "add rsp, 0x20",
    "movdqu xmm2, [rsp+0x00]",
    "movdqu xmm3, [rsp+0x10]",
    "add rsp, 0x20",
    "mov [rsp+0x68], rax", // replace return address with look_pull_after (or original if invalid)
    "movdqu xmm0, [rsp+0x40]",
    "movdqu xmm1, [rsp+0x50]",
    "mov rcx, [rsp+0x20]",
    "mov rdx, [rsp+0x28]",
    "mov r8, [rsp+0x30]",
    "mov r9, [rsp+0x38]",
    "add rsp, 0x68",
    "jmp qword ptr [rip + {orig}]",

    ".global look_pull_after",
    "look_pull_after:",
    // On entry after `ret`, rsp is 16n. Allocate 0x60 so rsp stays 16-byte aligned before `call`.
    "sub rsp, 0x60",
    "mov [rsp+0x00], rax",
    "movdqu [rsp+0x10], xmm0",
    "movdqu [rsp+0x20], xmm1",
    "movdqu [rsp+0x30], xmm2",
    "movdqu [rsp+0x40], xmm3",
    "sub rsp, 0x20",
    "call {ret}",
    "add rsp, 0x20",
    "mov r11, rax",        // save original return address
    "mov rax, [rsp+0x00]",
    "movdqu xmm0, [rsp+0x10]",
    "movdqu xmm1, [rsp+0x20]",
    "movdqu xmm2, [rsp+0x30]",
    "movdqu xmm3, [rsp+0x40]",
    "add rsp, 0x60",
    "jmp r11",
    enter = sym on_look_enter,
    ret = sym on_look_return,
    orig = sym ORIG_LOOK_PULL,
);

unsafe extern "C" {
    fn look_pull_detour();
    fn look_pull_after();
}

/// Waits for the mapped GTA VI 1.0.2.1 title image, validates its PE header
/// and `look_pull` entry, and installs the MinHook detour.
pub fn wait_and_install() -> Result<usize, String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    // The layer maps the game a moment after this starts and puts its own hooks
    // on it right then: wait for the mapped image, then a little longer, so that
    // this neither reads too early nor races the layer's own look_pull hook.
    let settle = Duration::from_secs(2);
    let mut seen: Option<(usize, Instant)> = None;
    let mut last_err = String::new();
    let (base, target) = loop {
        match find_title_base() {
            Some(b) if seen.is_some_and(|(at, _)| at == b) => {
                let since = seen.map_or(Duration::ZERO, |(_, t)| t.elapsed());
                if since >= settle {
                    let target = b + LOOK_PULL_RVA;
                    if !readable(target, LOOK_PULL_PROLOGUE.len()) {
                        last_err = "look_pull RVA is not readable".into();
                    } else {
                        let bytes = unsafe { std::slice::from_raw_parts(target as *const u8, LOOK_PULL_PROLOGUE.len()) };
                        let ok_entry = bytes == LOOK_PULL_PROLOGUE || bytes[0] == 0xE9 || (bytes[0] == 0xFF && bytes[1] == 0x25);
                        if ok_entry {
                            break (b, target);
                        }
                        last_err = format!("unexpected look_pull prologue: {bytes:02x?}");
                    }
                }
            }
            Some(b) => {
                tracing::info!(base = format_args!("{b:#x}"), "GyroAim found the game image; hooking in {} s", settle.as_secs());
                seen = Some((b, Instant::now()));
            }
            None => {}
        }
        if Instant::now() >= deadline {
            if !last_err.is_empty() {
                return Err(last_err);
            }
            return Err("timed out waiting for GTA VI build 1.0.2.1 image".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    // SAFETY: verified build 1.0.2.1 target; module is pinned for process lifetime.
    unsafe {
        let orig = MinHook::create_hook(target as *mut c_void, look_pull_detour as *const () as *mut c_void)
            .map_err(|e| format!("MinHook create_hook failed: {e:?}"))?;
        ORIG_LOOK_PULL.store(orig as usize, Ordering::Release);
        MinHook::enable_hook(target as *mut c_void)
            .map_err(|e| format!("MinHook enable_hook failed: {e:?}"))?;
    }
    game::set_title_base(base);
    HOOK_STATE.store(1, Ordering::Release);
    Ok(base)
}

pub fn mark_failed() {
    HOOK_STATE.store(2, Ordering::Release);
}

fn find_title_base() -> Option<usize> {
    if let Some(base) = find_via_vicehook() {
        return Some(base);
    }
    scan_memory_for_title()
}

fn find_via_vicehook() -> Option<usize> {
    unsafe {
        let vh = GetModuleHandleW(w!("ViceHook.dll"));
        if vh.is_null() {
            return None;
        }
        let get_ver: unsafe extern "C" fn() -> u32 =
            std::mem::transmute(GetProcAddress(vh, c"getGameVersion".as_ptr().cast())?);
        let get_base: unsafe extern "C" fn() -> *mut c_void =
            std::mem::transmute(GetProcAddress(vh, c"getGameBase".as_ptr().cast())?);
        if get_ver() != game::BUILD_TIMESTAMP {
            return None;
        }
        let base = get_base() as usize;
        is_target_pe(base).then_some(base)
    }
}

fn scan_memory_for_title() -> Option<usize> {
    let mut addr = 0x1_0000usize;
    while addr < 0x0000_7fff_0000_0000 {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let got = unsafe { VirtualQuery(addr as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if got == 0 {
            break;
        }
        let base = info.BaseAddress as usize;
        let next = base.saturating_add(info.RegionSize);
        // Only a mapped image: a plain copy of the game file in memory (as the
        // layer reads it before mapping it) has the same header but not the
        // same layout.
        if info.State == MEM_COMMIT
            && info.Type == MEM_IMAGE
            && info.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0
            && is_target_pe(base)
        {
            return Some(base);
        }
        if next <= addr {
            break;
        }
        addr = next;
    }
    None
}

fn is_target_pe(base: usize) -> bool {
    if base == 0 || !readable(base, 0x100) {
        return false;
    }
    unsafe {
        if *(base as *const u16) != 0x5A4D {
            return false;
        }
        let e_lfanew = *((base + 0x3C) as *const u32) as usize;
        if e_lfanew < 0x40 || e_lfanew > 0x1000 || !readable(base + e_lfanew, 0x58) {
            return false;
        }
        let nt = base + e_lfanew;
        if *(nt as *const u32) != 0x4550 {
            return false;
        }
        let timestamp = *((nt + 0x08) as *const u32);
        let size_of_image = *((nt + 0x50) as *const u32) as usize;
        timestamp == game::BUILD_TIMESTAMP && size_of_image >= game::MIN_IMAGE_SIZE
    }
}

fn readable(addr: usize, len: usize) -> bool {
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let got = unsafe { VirtualQuery(addr as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
    got != 0
        && info.State == MEM_COMMIT
        && info.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0
        && addr.checked_add(len).is_some_and(|end| end <= info.BaseAddress as usize + info.RegionSize)
}
