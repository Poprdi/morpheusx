use super::lifecycle::terminate_process_inner;
use super::state::{
    cleanup_stale_waiters, clear_futex_waiter, clear_waiter_all, core_should_park,
    mark_core_active_tsc, mark_core_idle_enter, mark_core_idle_exit, mark_core_idle_tick,
    process_table, record_tier_hit, refresh_balanced_system_mode, scheduler_system_state,
    set_percpu_fpu_ptr, set_percpu_next_cr3, set_this_core_pid, this_core_index, this_core_pid,
    transition_core_state, update_core_load_ewma, update_park_hysteresis, SchedulerCoreState,
    SchedulerSystemState, SchedulerTransitionReason, IDLE_TSC_TOTAL, KERNEL_CR3,
    KERNEL_HLT_ENTRY_TSC, KERNEL_LAST_WAS_IDLE, KERNEL_SKIP_STREAK, MAX_CPUS, MAX_KERNEL_SKIP,
    PROCESS_TABLE_LOCK, TICK_COUNT,
};
use crate::hal;
use crate::process::signals::SignalAction;
use crate::process::{
    BlockReason, CpuContext, ProcessPolicyClass, ProcessPowerMode, ProcessState, MAX_PROCESSES,
};
use crate::sched_hooks;
use crate::serial::{put_hex32, puts};
use core::sync::atomic::{AtomicU32, Ordering};

const STARVATION_FORCE_TICKS: u32 = 64;
const STALE_WAITER_CLEANUP_INTERVAL: u32 = 1024;

static mut AP_IDLE_CTX: [CpuContext; MAX_CPUS] = [const { CpuContext::zeroed() }; MAX_CPUS];
/// Per core: zombie PID switched away from on the previous tick (`u32::MAX` = none).
static RETIRING: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(u32::MAX) }; MAX_CPUS];

#[inline(never)]
unsafe fn ap_idle_hlt_loop() -> ! {
    loop {
        hal().cpu().halt_wait_irq();
    }
}

#[inline(never)]
unsafe fn ap_quiesce_hlt_loop(core_idx: u32) -> ! {
    hal().smp().shutdown_quiesce_ack(core_idx);
    hal().cpu().disable_interrupts();
    loop {
        hal().cpu().halt_no_irq();
    }
}

unsafe fn ap_idle_context(core_idx: u32) -> &'static CpuContext {
    let ctx = &mut AP_IDLE_CTX[core_idx as usize];
    let boot_rsp = hal().smp().pcpu_boot_kernel_rsp();
    // CpuContext is opaque (morpheus-hal-api); KERNEL_CS/DS live inside the HAL impl.
    *ctx = CpuContext::zeroed();
    hal()
        .cpu()
        .ctx_init_kernel(ctx, ap_idle_hlt_loop as *const () as usize as u64, boot_rsp);
    ctx
}

#[no_mangle]
pub unsafe extern "C" fn scheduler_tick(current_ctx: &CpuContext) -> &'static CpuContext {
    let core_idx = this_core_index();

    if hal().smp().shutdown_quiesce_requested() && !hal().smp().is_reboot_owner(core_idx) {
        ap_quiesce_hlt_loop(core_idx);
    }

    let tick = TICK_COUNT.fetch_add(1, Ordering::Relaxed);
    let now_tsc = hal().timer().read_tsc();

    if core_idx == 0 {
        sched_hooks::fb_present_tick();
        crate::ps2_mouse::poll();
    }

    // Catch-all for close events parked by an in-ISR signal kill (the
    // deliver_pending_signals below runs under the table lock and cannot
    // publish inline). Must precede the lock: set_ready takes it.
    crate::pipe::publish_pending_close_events();

    PROCESS_TABLE_LOCK.lock();

    // This core now runs on a different stack than the zombie it left last tick.
    let retiring = RETIRING[core_idx as usize].swap(u32::MAX, Ordering::Relaxed);
    if retiring != u32::MAX {
        if let Some(Some(p)) = process_table().get_mut(retiring as usize) {
            if p.running_on == core_idx {
                p.running_on = u32::MAX;
            }
        }
        super::wait::request_reap();
    }

    if core_idx == 0 && tick % STALE_WAITER_CLEANUP_INTERVAL == 0 {
        cleanup_stale_waiters();
    }

    let cur_pid = this_core_pid() as usize;

    if cur_pid == 0 && core_idx != 0 {
        deliver_pending_signals(0);
        wake_expired_sleepers();

        let next_pid = pick_next(0, true, core_idx);
        if next_pid == 0 {
            if core_should_park(core_idx) {
                let _ = transition_core_state(
                    core_idx,
                    SchedulerCoreState::Parked,
                    now_tsc,
                    SchedulerTransitionReason::HysteresisPark,
                );
            } else {
                let _ = transition_core_state(
                    core_idx,
                    SchedulerCoreState::LightIdle,
                    now_tsc,
                    SchedulerTransitionReason::TickIdle,
                );
            }
            mark_core_idle_tick(core_idx);
            mark_core_idle_enter(core_idx, now_tsc);
            set_percpu_fpu_ptr(0);
            set_percpu_next_cr3(KERNEL_CR3);
            let boot_rsp = hal().smp().pcpu_boot_kernel_rsp();
            hal().smp().set_kernel_stack_for_core(core_idx, boot_rsp);
            hal().smp().pcpu_set_kernel_syscall_rsp(boot_rsp);
            PROCESS_TABLE_LOCK.unlock();
            return ap_idle_context(core_idx);
        }

        let _ = transition_core_state(
            core_idx,
            SchedulerCoreState::Active,
            now_tsc,
            SchedulerTransitionReason::WakeWork,
        );
        mark_core_idle_exit(core_idx, now_tsc);
        mark_core_active_tsc(core_idx, now_tsc);
        set_this_core_pid(next_pid as u32);
        let result = if let Some(Some(next)) = process_table().get_mut(next_pid) {
            next.state = ProcessState::Running;
            next.run_start_tsc = now_tsc;
            next.running_on = core_idx;

            if next.kernel_stack_top != 0 {
                hal()
                    .smp()
                    .set_kernel_stack_for_core(core_idx, next.kernel_stack_top);
                hal()
                    .smp()
                    .pcpu_set_kernel_syscall_rsp(next.kernel_stack_top);
            }
            if hal().phys().is_valid_cr3(next.cr3) {
                set_percpu_next_cr3(next.cr3);
            }
            let fpu_ptr = &mut next.fpu_state as *mut morpheus_hal_api::FpuState as u64;
            set_percpu_fpu_ptr(fpu_ptr);
            hal().cpu().set_user_tls_base(next.tls_base);
            &next.context
        } else {
            set_this_core_pid(0);
            set_percpu_fpu_ptr(0);
            set_percpu_next_cr3(KERNEL_CR3);
            let boot_rsp = hal().smp().pcpu_boot_kernel_rsp();
            hal().smp().set_kernel_stack_for_core(core_idx, boot_rsp);
            hal().smp().pcpu_set_kernel_syscall_rsp(boot_rsp);
            PROCESS_TABLE_LOCK.unlock();
            return ap_idle_context(core_idx);
        };

        PROCESS_TABLE_LOCK.unlock();
        return result;
    }

    let hlt_entry = KERNEL_HLT_ENTRY_TSC.swap(0, Ordering::Relaxed);
    let kernel_was_idle = cur_pid == 0 && hlt_entry != 0 && core_idx == 0;

    if cur_pid == 0 && core_idx == 0 {
        KERNEL_LAST_WAS_IDLE.store(kernel_was_idle, Ordering::Relaxed);
    }

    if let Some(Some(cur)) = process_table().get_mut(cur_pid) {
        cur.context = *current_ctx;

        // Ring-3 frames need RPL=3 on SS. CpuContext is opaque, so route
        // through the HAL ctx_is_user_mode / ctx_set_user_mode predicate pair.
        let h = hal();
        if h.cpu().ctx_is_user_mode(&cur.context) {
            h.cpu().ctx_set_user_mode(&mut cur.context, true);
        }

        cur.cpu_ticks += 1;

        if kernel_was_idle {
            let active_tsc = hlt_entry.saturating_sub(cur.run_start_tsc);
            let idle_tsc_q = now_tsc.saturating_sub(hlt_entry);
            cur.cpu_tsc = cur.cpu_tsc.saturating_add(active_tsc);
            IDLE_TSC_TOTAL.fetch_add(idle_tsc_q, Ordering::Relaxed);
        } else {
            cur.cpu_tsc = cur
                .cpu_tsc
                .saturating_add(now_tsc.saturating_sub(cur.run_start_tsc));
        }

        if cur.state == ProcessState::Running {
            cur.state = ProcessState::Ready;
        }
        cur.running_on = u32::MAX;
    }

    deliver_pending_signals(cur_pid as u32);

    // A zombie leaving this core (its own exit or a kill just delivered) still
    // hosts this interrupt's frame on its kernel stack until the iretq below.
    // Keep it on-cpu, hence unreapable, until this core's next tick.
    if cur_pid != 0 {
        if let Some(Some(cur)) = process_table().get_mut(cur_pid) {
            if cur.state == ProcessState::Zombie {
                cur.running_on = core_idx;
                RETIRING[core_idx as usize].store(cur_pid as u32, Ordering::Relaxed);
            }
        }
    }

    wake_expired_sleepers();

    let compositor_active = sched_hooks::compositor_active();
    let skip_kernel = if compositor_active || core_idx != 0 {
        core_idx != 0
    } else {
        KERNEL_LAST_WAS_IDLE.load(Ordering::Relaxed)
    };
    let next_pid = pick_next(cur_pid, skip_kernel, core_idx);

    if next_pid == 0 && core_idx != 0 {
        if core_should_park(core_idx) {
            let _ = transition_core_state(
                core_idx,
                SchedulerCoreState::Parked,
                now_tsc,
                SchedulerTransitionReason::HysteresisPark,
            );
        } else {
            let _ = transition_core_state(
                core_idx,
                SchedulerCoreState::LightIdle,
                now_tsc,
                SchedulerTransitionReason::TickIdle,
            );
        }
        mark_core_idle_tick(core_idx);
        mark_core_idle_enter(core_idx, now_tsc);
        set_this_core_pid(0);
        set_percpu_fpu_ptr(0);
        set_percpu_next_cr3(KERNEL_CR3);
        let boot_rsp = hal().smp().pcpu_boot_kernel_rsp();
        hal().smp().set_kernel_stack_for_core(core_idx, boot_rsp);
        hal().smp().pcpu_set_kernel_syscall_rsp(boot_rsp);
        PROCESS_TABLE_LOCK.unlock();
        return ap_idle_context(core_idx);
    }

    let _ = transition_core_state(
        core_idx,
        SchedulerCoreState::Active,
        now_tsc,
        SchedulerTransitionReason::TickWork,
    );
    mark_core_idle_exit(core_idx, now_tsc);
    mark_core_active_tsc(core_idx, now_tsc);
    set_this_core_pid(next_pid as u32);

    let result = if let Some(Some(next)) = process_table().get_mut(next_pid) {
        next.state = ProcessState::Running;
        next.run_start_tsc = now_tsc;
        next.running_on = core_idx;

        if next.kernel_stack_top != 0 {
            hal()
                .smp()
                .set_kernel_stack_for_core(core_idx, next.kernel_stack_top);
            if hal().smp().percpu_ready() {
                hal()
                    .smp()
                    .pcpu_set_kernel_syscall_rsp(next.kernel_stack_top);
            }
        }

        if hal().phys().is_valid_cr3(next.cr3) {
            set_percpu_next_cr3(next.cr3);
        }

        let fpu_ptr = &mut next.fpu_state as *mut morpheus_hal_api::FpuState as u64;
        set_percpu_fpu_ptr(fpu_ptr);
        hal().cpu().set_user_tls_base(next.tls_base);

        &next.context
    } else {
        if core_idx != 0 {
            set_this_core_pid(0);
            set_percpu_fpu_ptr(0);
            set_percpu_next_cr3(KERNEL_CR3);
            let boot_rsp = hal().smp().pcpu_boot_kernel_rsp();
            hal().smp().set_kernel_stack_for_core(core_idx, boot_rsp);
            hal().smp().pcpu_set_kernel_syscall_rsp(boot_rsp);
            PROCESS_TABLE_LOCK.unlock();
            return ap_idle_context(core_idx);
        }
        set_this_core_pid(0);
        set_percpu_fpu_ptr(0);
        set_percpu_next_cr3(KERNEL_CR3);
        if let Some(Some(cur)) = process_table().get(cur_pid) {
            &cur.context
        } else {
            core::mem::transmute::<&CpuContext, &'static CpuContext>(current_ctx)
        }
    };

    PROCESS_TABLE_LOCK.unlock();

    result
}

pub(super) unsafe fn wake_expired_sleepers() {
    let timed_count = super::state::TIMED_BLOCK_COUNT.load(Ordering::Relaxed);
    if timed_count == 0 {
        return;
    }
    let now = hal().timer().read_tsc();
    let earliest = super::state::EARLIEST_DEADLINE.load(Ordering::Relaxed);
    if now < earliest {
        return;
    }

    let mut found_any = false;
    let mut new_earliest = u64::MAX;

    for proc in process_table().iter_mut().flatten() {
        match proc.state {
            ProcessState::Blocked(BlockReason::Sleep(deadline)) => {
                if now >= deadline {
                    proc.state = ProcessState::Ready;
                    super::state::TIMED_BLOCK_COUNT.fetch_sub(1, Ordering::Relaxed);
                } else {
                    new_earliest = new_earliest.min(deadline);
                    found_any = true;
                }
            },
            ProcessState::Blocked(BlockReason::FutexWait(_)) => {
                if proc.futex_deadline != 0 && now >= proc.futex_deadline {
                    if let ProcessState::Blocked(BlockReason::FutexWait(addr)) = proc.state {
                        clear_futex_waiter(proc.pid, addr);
                    }
                    proc.state = ProcessState::Ready;
                    proc.futex_deadline = 0;
                    proc.futex_timed_out = true;
                    super::state::TIMED_BLOCK_COUNT.fetch_sub(1, Ordering::Relaxed);
                } else if proc.futex_deadline != 0 {
                    new_earliest = new_earliest.min(proc.futex_deadline);
                    found_any = true;
                }
            },
            // epoll_wait/blocking-socket timeout: same deadline machinery as futex.
            ProcessState::Blocked(BlockReason::IoReady(_)) => {
                if proc.futex_deadline != 0 && now >= proc.futex_deadline {
                    proc.state = ProcessState::Ready;
                    proc.futex_deadline = 0;
                    proc.futex_timed_out = true;
                    super::state::TIMED_BLOCK_COUNT.fetch_sub(1, Ordering::Relaxed);
                } else if proc.futex_deadline != 0 {
                    new_earliest = new_earliest.min(proc.futex_deadline);
                    found_any = true;
                }
            },
            _ => {},
        }
    }

    // Refresh earliest so the next tick can fast-path skip the O(N) scan.
    if found_any {
        super::state::EARLIEST_DEADLINE.store(new_earliest, Ordering::Relaxed);
    } else {
        super::state::EARLIEST_DEADLINE.store(u64::MAX, Ordering::Relaxed);
    }
}

unsafe fn pick_next(current: usize, skip_kernel: bool, core_idx: u32) -> usize {
    if hal().smp().shutdown_quiesce_requested() && hal().smp().is_reboot_owner(core_idx) {
        return 0;
    }

    let n = MAX_PROCESSES;
    let is_bsp = core_idx == 0;
    let system_state = scheduler_system_state();

    #[inline(always)]
    fn priority_weight(priority: u8) -> u8 {
        // priority 0 = highest; map to weight buckets 8..=1.
        1 + ((255u16.saturating_sub(priority as u16) >> 5) as u8)
    }

    #[inline(always)]
    fn policy_bonus(class: ProcessPolicyClass) -> i32 {
        match class {
            ProcessPolicyClass::LatencyCritical => 48,
            ProcessPolicyClass::Interactive => 24,
            ProcessPolicyClass::Throughput => 8,
            ProcessPolicyClass::Background => 0,
        }
    }

    #[inline(always)]
    fn mode_bonus(system_state: SchedulerSystemState, mode: ProcessPowerMode) -> i32 {
        match system_state {
            SchedulerSystemState::PerfBoost => match mode {
                ProcessPowerMode::Performance => 16,
                ProcessPowerMode::Balanced => 8,
                ProcessPowerMode::Eco => 0,
                ProcessPowerMode::ThermalClamp => -8,
            },
            // Balanced: neutral; power hints applied later via syscalls.
            SchedulerSystemState::Balanced => 0,
            SchedulerSystemState::EcoBias => match mode {
                ProcessPowerMode::Performance => 0,
                ProcessPowerMode::Balanced => 8,
                ProcessPowerMode::Eco => 16,
                ProcessPowerMode::ThermalClamp => -8,
            },
            SchedulerSystemState::ThermalGuard => match mode {
                ProcessPowerMode::Performance => -16,
                ProcessPowerMode::Balanced => 8,
                ProcessPowerMode::Eco => 12,
                ProcessPowerMode::ThermalClamp => 4,
            },
            SchedulerSystemState::ThermalEmergency => match mode {
                ProcessPowerMode::Performance => -32,
                ProcessPowerMode::Balanced => 8,
                ProcessPowerMode::Eco => 16,
                ProcessPowerMode::ThermalClamp => 8,
            },
        }
    }

    #[inline(always)]
    fn thermal_disallow(system_state: SchedulerSystemState, mode: ProcessPowerMode) -> bool {
        matches!(system_state, SchedulerSystemState::ThermalEmergency)
            && matches!(mode, ProcessPowerMode::Performance)
    }

    #[inline(always)]
    fn clamped_importance(raw: u8) -> u8 {
        raw.clamp(1, 16)
    }

    #[inline(always)]
    fn affinity_bonus(mask: u64, core_idx: u32) -> i32 {
        if core_idx < 64 {
            if (mask & (1u64 << core_idx)) != 0 {
                6
            } else {
                -6
            }
        } else {
            0
        }
    }

    #[inline(always)]
    fn effective_weight(system_state: SchedulerSystemState, p: &crate::process::Process) -> u8 {
        let base = priority_weight(p.priority) as i16;
        let importance_adj = (clamped_importance(p.importance_16) as i16 - 8) / 2;
        let thermal_adj = if thermal_disallow(system_state, p.power_mode) {
            -2
        } else {
            0
        };
        (base + importance_adj + thermal_adj).clamp(1, 16) as u8
    }

    #[inline(always)]
    fn pick_score(
        system_state: SchedulerSystemState,
        p: &crate::process::Process,
        delta: usize,
        core_idx: u32,
    ) -> i32 {
        let importance = (clamped_importance(p.importance_16) as i32) * 8;
        let wait_bonus = (p.sched_wait_ticks.min(64) / 4) as i32;
        let rr_locality = 64 - (delta as i32).min(64);
        importance
            + wait_bonus
            + rr_locality
            + policy_bonus(p.policy_class)
            + mode_bonus(system_state, p.power_mode)
            + affinity_bonus(p.affinity_mask, core_idx)
    }

    let streak = KERNEL_SKIP_STREAK.load(Ordering::Relaxed);
    let skip_kernel = if is_bsp && skip_kernel && streak >= MAX_KERNEL_SKIP {
        KERNEL_SKIP_STREAK.store(0, Ordering::Relaxed);
        false
    } else {
        skip_kernel
    };

    // BSP ages ready tasks each tick; bounds starvation.
    if is_bsp {
        for proc in process_table().iter_mut().flatten() {
            if proc.state == ProcessState::Ready && proc.running_on == u32::MAX {
                proc.sched_wait_ticks = proc.sched_wait_ticks.saturating_add(1);
            } else if proc.state != ProcessState::Running {
                proc.sched_wait_ticks = 0;
                proc.sched_budget_left = 0;
            }
        }
    }

    let mut ready_count = 0u32;
    for p in process_table().iter().flatten() {
        if p.state == ProcessState::Ready && p.running_on == u32::MAX {
            ready_count = ready_count.saturating_add(1);
        }
    }
    update_core_load_ewma(core_idx, ready_count);
    update_park_hysteresis(core_idx, ready_count);
    if is_bsp {
        refresh_balanced_system_mode();
    }

    record_tier_hit(0);

    // Hard starvation bound: any long-waiting ready task preempts RR.
    let mut forced_starving: Option<usize> = None;
    for delta in 1..=n {
        let candidate = (current + delta) % n;
        if candidate == 0 && (!is_bsp || skip_kernel) {
            continue;
        }
        if let Some(Some(p)) = process_table().get(candidate) {
            if p.running_on == u32::MAX
                && p.state == ProcessState::Ready
                && p.sched_wait_ticks >= STARVATION_FORCE_TICKS
            {
                forced_starving = Some(candidate);
                break;
            }
        }
    }

    if let Some(candidate) = forced_starving {
        record_tier_hit(1);
        if let Some(Some(p)) = process_table().get_mut(candidate) {
            if p.sched_budget_left == 0 {
                p.effective_weight_cache = effective_weight(system_state, p);
                p.sched_budget_left = p.effective_weight_cache;
            }
            p.sched_budget_left = p.sched_budget_left.saturating_sub(1);
            p.sched_wait_ticks = 0;
        }
        if is_bsp {
            if candidate == 0 {
                KERNEL_SKIP_STREAK.store(0, Ordering::Relaxed);
            } else if skip_kernel {
                KERNEL_SKIP_STREAK.fetch_add(1, Ordering::Relaxed);
            }
        }
        return candidate;
    }

    // Weighted pass: thermal × system × policy.
    record_tier_hit(2);
    record_tier_hit(3);
    record_tier_hit(4);
    let mut best_candidate: Option<(usize, i32)> = None;
    for delta in 1..=n {
        let candidate = (current + delta) % n;
        if candidate == 0 && (!is_bsp || skip_kernel) {
            continue;
        }
        if let Some(Some(p)) = process_table().get(candidate) {
            if p.running_on != u32::MAX {
                continue;
            }
            if p.state != ProcessState::Ready || p.sched_budget_left == 0 {
                continue;
            }
            if thermal_disallow(system_state, p.power_mode) {
                continue;
            }
            let score = pick_score(system_state, p, delta, core_idx);
            if let Some((_, best_score)) = best_candidate {
                if score > best_score {
                    best_candidate = Some((candidate, score));
                }
            } else {
                best_candidate = Some((candidate, score));
            }
        }
    }

    if let Some((candidate, _)) = best_candidate {
        if let Some(Some(pm)) = process_table().get_mut(candidate) {
            pm.sched_budget_left = pm.sched_budget_left.saturating_sub(1);
            pm.sched_wait_ticks = 0;
        }
        if is_bsp {
            if candidate == 0 {
                KERNEL_SKIP_STREAK.store(0, Ordering::Relaxed);
            } else if skip_kernel {
                KERNEL_SKIP_STREAK.fetch_add(1, Ordering::Relaxed);
            }
        }
        return candidate;
    }

    // Epoch rollover: no one had budget, refill ready tasks by priority weight.
    for proc in process_table().iter_mut().flatten() {
        if proc.state == ProcessState::Ready && proc.running_on == u32::MAX {
            proc.effective_weight_cache = effective_weight(system_state, proc);
            proc.sched_budget_left = proc.effective_weight_cache;
        }
    }

    best_candidate = None;
    for delta in 1..=n {
        let candidate = (current + delta) % n;
        if candidate == 0 && (!is_bsp || skip_kernel) {
            continue;
        }
        if let Some(Some(p)) = process_table().get(candidate) {
            if p.running_on != u32::MAX {
                continue;
            }
            if p.state != ProcessState::Ready || p.sched_budget_left == 0 {
                continue;
            }
            if thermal_disallow(system_state, p.power_mode) {
                continue;
            }
            let score = pick_score(system_state, p, delta, core_idx);
            if let Some((_, best_score)) = best_candidate {
                if score > best_score {
                    best_candidate = Some((candidate, score));
                }
            } else {
                best_candidate = Some((candidate, score));
            }
        }
    }

    if let Some((candidate, _)) = best_candidate {
        if let Some(Some(pm)) = process_table().get_mut(candidate) {
            pm.sched_budget_left = pm.sched_budget_left.saturating_sub(1);
            pm.sched_wait_ticks = 0;
        }
        if is_bsp {
            if candidate == 0 {
                KERNEL_SKIP_STREAK.store(0, Ordering::Relaxed);
            } else if skip_kernel {
                KERNEL_SKIP_STREAK.fetch_add(1, Ordering::Relaxed);
            }
        }
        return candidate;
    }

    if is_bsp {
        record_tier_hit(5);
        KERNEL_SKIP_STREAK.store(0, Ordering::Relaxed);
        for delta in 1..=n {
            let candidate = (current + delta) % n;
            if let Some(Some(p)) = process_table().get(candidate) {
                if p.running_on != u32::MAX {
                    continue;
                }
                if p.state == ProcessState::Ready {
                    if let Some(Some(pm)) = process_table().get_mut(candidate) {
                        if pm.sched_budget_left == 0 {
                            pm.effective_weight_cache = effective_weight(system_state, pm);
                            pm.sched_budget_left = pm.effective_weight_cache;
                        }
                        pm.sched_budget_left = pm.sched_budget_left.saturating_sub(1);
                        pm.sched_wait_ticks = 0;
                    }
                    return candidate;
                }
            }
        }
    }

    if let Some(Some(p)) = process_table().get(current) {
        // Boot-critical scheduler guard: keep the explicit "idle on AP" form verbatim.
        #[allow(clippy::nonminimal_bool)]
        if p.state.is_runnable() && !(current == 0 && !is_bsp) {
            if let Some(Some(pm)) = process_table().get_mut(current) {
                if pm.sched_budget_left == 0 {
                    pm.effective_weight_cache = effective_weight(system_state, pm);
                    pm.sched_budget_left = pm.effective_weight_cache;
                }
                pm.sched_budget_left = pm.sched_budget_left.saturating_sub(1);
                pm.sched_wait_ticks = 0;
            }
            return current;
        }
    }
    0
}

pub(super) unsafe fn deliver_pending_signals(pid: u32) {
    let proc = match process_table()
        .get_mut(pid as usize)
        .and_then(|s| s.as_mut())
    {
        Some(p) => p,
        None => return,
    };

    if proc.in_signal_handler {
        return;
    }

    while let Some(sig) = proc.pending_signals.take_next() {
        let handler = proc
            .signal_handlers
            .get(sig as u8 as usize)
            .copied()
            .unwrap_or(0);
        if handler == 1 {
            continue;
        }
        if handler > 1 {
            proc.saved_signal_context = proc.context;
            proc.saved_signal_fpu = proc.fpu_state;
            proc.in_signal_handler = true;

            // CpuContext is opaque (morpheus-hal-api); route through HAL
            // accessors for rip/rsp + arg0 (rdi on x86_64).
            let h = hal();
            let aligned_rsp = (h.cpu().ctx_get_sp(&proc.context) & !0xF) - 8;
            h.cpu().ctx_set_ip(&mut proc.context, handler);
            h.cpu().ctx_set_arg(&mut proc.context, 0, sig as u8 as u64);
            h.cpu().ctx_set_sp(&mut proc.context, aligned_rsp);

            return;
        }
        match sig.default_action() {
            SignalAction::Terminate => {
                puts("[SCHED] signal -> PID ");
                put_hex32(pid);
                puts(" terminated\n");
                terminate_process_inner(proc, 0, sig as u8);
                return;
            },
            SignalAction::Stop => {
                clear_waiter_all(pid);
                proc.state = ProcessState::Blocked(BlockReason::Io);
                return;
            },
            SignalAction::Continue => {
                if let ProcessState::Blocked(_) = proc.state {
                    clear_waiter_all(pid);
                    proc.state = ProcessState::Ready;
                }
            },
            SignalAction::Ignore => {},
        }
    }
}
