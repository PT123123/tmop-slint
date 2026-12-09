#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod viewmodel;

slint::include_modules!();

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use viewmodel::ViewModel;

struct Toast {
    text: String,
    until: Instant,
}

fn main() -> Result<(), slint::PlatformError> {
    // The femtovg/OpenGL and wgpu backends reserve 240-310 MB of private memory through the
    // integrated-GPU driver. The software renderer keeps it around 20 MB; the vendored
    // i-slint-renderer-software skips the resize frame that upstream 1.19 aborts on.
    slint::BackendSelector::new()
        .renderer_name("software".to_string())
        .select()?;

    const REFRESH_MS: u64 = 2000;

    let _sampler = crate::core::sampler::Sampler::start(REFRESH_MS);
    let shared = _sampler.shared();

    let ui = AppWindow::new()?;
    ui.set_backdrop(pre_render_backdrop());
    let vm = Rc::new(RefCell::new(ViewModel::default()));
    let toast = Rc::new(RefCell::new(Toast {
        text: String::new(),
        until: Instant::now(),
    }));
    let pending_kill = Rc::new(Cell::new(0i32));
    let process_model = Rc::new(slint::VecModel::<ProcessRow>::default());
    ui.set_processes(process_model.clone().into());

    {
        let vm = vm.clone();
        ui.on_search_changed(move |text| {
            vm.borrow_mut().set_search(text.to_string());
        });
    }
    {
        let vm = vm.clone();
        ui.on_set_filter(move |index| {
            vm.borrow_mut().set_filter(index);
        });
    }
    {
        let vm = vm.clone();
        let weak = ui.as_weak();
        ui.on_sort_by(move |column| {
            let (key, asc) = {
                let mut state = vm.borrow_mut();
                state.toggle_sort(column.as_str());
                (state.sort_key(), state.asc)
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_sort_col(key.into());
                ui.set_sort_asc(asc);
            }
        });
    }
    {
        let vm = vm.clone();
        ui.on_select_process(move |pid| {
            vm.borrow_mut().select(pid);
        });
    }
    {
        let vm = vm.clone();
        ui.on_set_tree_mode(move |mode| {
            vm.borrow_mut().set_tree_mode(mode == 1);
        });
    }
    {
        let vm = vm.clone();
        ui.on_tree_toggle(move |pid| {
            vm.borrow_mut().toggle_expand(pid);
        });
    }
    {
        let weak = ui.as_weak();
        let toast = toast.clone();
        let vm = vm.clone();
        ui.on_copy_list(move || {
            let csv = vm.borrow().visible_csv();
            let message = if csv.lines().count() <= 1 {
                "列表还没有数据".to_string()
            } else {
                copy_text(csv)
            };
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, message);
            }
        });
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_refresh(move || {
            if let Ok(mut guard) = shared.lock() {
                guard.force_refresh = true;
            }
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, "正在刷新进程列表…");
            }
        });
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        let pending = pending_kill.clone();
        ui.on_ask_kill(move |pid| {
            pending.set(pid);
            let name = shared
                .lock()
                .ok()
                .and_then(|guard| {
                    guard
                        .processes
                        .iter()
                        .find(|process| process.pid == pid as u32)
                        .map(|process| process.name.clone())
                })
                .unwrap_or_else(|| format!("PID {pid}"));
            if let Some(ui) = weak.upgrade() {
                ui.set_confirm_name(name.into());
                ui.set_confirm_open(true);
            }
        });
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        let pending = pending_kill.clone();
        ui.on_confirm_kill(move || {
            let pid = pending.get();
            let result = crate::core::processes::end_task(pid as u32);
            if let Some(ui) = weak.upgrade() {
                match result {
                    Ok(()) => show_toast(&ui, &toast, format!("已结束进程 {pid}")),
                    Err(error) => show_toast(&ui, &toast, error),
                }
            }
            if let Ok(mut guard) = shared.lock() {
                guard.force_refresh = true;
            }
        });
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_diag_toggle_pause(move || {
            let paused = shared
                .lock()
                .map(|mut guard| guard.diag.toggle_paused())
                .unwrap_or(false);
            if let Some(ui) = weak.upgrade() {
                ui.set_diag_paused(paused);
                show_toast(
                    &ui,
                    &toast,
                    if paused {
                        "诊断采样已暂停"
                    } else {
                        "诊断采样已继续"
                    },
                );
            }
        });
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_diag_clear(move || {
            if let Ok(mut guard) = shared.lock() {
                guard.diag.clear();
            }
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, "诊断统计已清空");
            }
        });
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_diag_mark(move || {
            let label = shared
                .lock()
                .ok()
                .and_then(|mut guard| guard.diag.mark())
                .map(|mark| mark.label)
                .unwrap_or_else(|| "无法标记".to_string());
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, format!("已标记 {label}"));
            }
        });
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_diag_copy(move || {
            let report = shared
                .lock()
                .map(|guard| guard.diag.report())
                .unwrap_or_default();
            let message = match arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(report))
            {
                Ok(()) => "诊断报告已复制到剪贴板".to_string(),
                Err(error) => format!("复制失败：{error}"),
            };
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, message);
            }
        });
    }
    {
        let vm = vm.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_copy_pid(move || {
            let pid = vm.borrow().selected_pid;
            let message = if pid <= 0 {
                "没有选择进程".to_string()
            } else {
                copy_text(pid.to_string())
            };
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, message);
            }
        });
    }
    {
        let vm = vm.clone();
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_copy_command(move || {
            let pid = vm.borrow().selected_pid;
            let cmd = selected_cmd(&shared, pid);
            let message = if cmd.is_empty() {
                "没有可复制的命令行".to_string()
            } else {
                copy_text(cmd)
            };
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, message);
            }
        });
    }
    {
        let vm = vm.clone();
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_copy_path(move || {
            let pid = vm.borrow().selected_pid;
            let exe = selected_exe(&shared, pid);
            let message = if exe.is_empty() {
                "没有可复制的路径".to_string()
            } else {
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(exe)) {
                    Ok(()) => "路径已复制到剪贴板".to_string(),
                    Err(error) => format!("复制失败：{error}"),
                }
            };
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, message);
            }
        });
    }
    {
        let vm = vm.clone();
        let shared = shared.clone();
        let weak = ui.as_weak();
        let toast = toast.clone();
        ui.on_open_location(move || {
            let pid = vm.borrow().selected_pid;
            let exe = selected_exe(&shared, pid);
            let message = open_location(&exe);
            if let Some(ui) = weak.upgrade() {
                show_toast(&ui, &toast, message);
            }
        });
    }

    let timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        let vm = vm.clone();
        let process_model = process_model.clone();
        let toast = toast.clone();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(REFRESH_MS),
            move || {
                if let Some(ui) = weak.upgrade() {
                    // Skip the property churn while minimized; the next tick fills in the rest.
                    if ui.window().is_minimized() {
                        return;
                    }
                    apply_ui(&ui, &shared, &vm, &process_model, &toast);
                }
            },
        );
    }

    apply_ui(&ui, &shared, &vm, &process_model, &toast);
    ui.run()?;
    let _ = timer;
    Ok(())
}

fn selected_exe(shared: &Arc<Mutex<crate::core::sampler::Shared>>, pid: i32) -> String {
    if pid <= 0 {
        return String::new();
    }
    shared
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .processes
                .iter()
                .find(|process| process.pid == pid as u32)
                .map(|process| process.exe.clone())
        })
        .unwrap_or_default()
}

fn selected_cmd(shared: &Arc<Mutex<crate::core::sampler::Shared>>, pid: i32) -> String {
    if pid <= 0 {
        return String::new();
    }
    shared
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .processes
                .iter()
                .find(|process| process.pid == pid as u32)
                .map(|process| process.cmd.clone())
        })
        .unwrap_or_default()
}

fn copy_text(value: String) -> String {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(value)) {
        Ok(()) => "已复制到剪贴板".to_string(),
        Err(error) => format!("复制失败：{error}"),
    }
}

fn open_location(exe: &str) -> String {
    if exe.is_empty() || !std::path::Path::new(exe).exists() {
        return "找不到可执行文件路径".to_string();
    }
    let spawned = if cfg!(target_os = "windows") {
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{exe}"))
            .spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
            .arg("-R")
            .arg(exe)
            .spawn()
    } else {
        std::process::Command::new("xdg-open")
            .arg(
                std::path::Path::new(exe)
                    .parent()
                    .unwrap_or(std::path::Path::new(".")),
            )
            .spawn()
    };
    match spawned {
        Ok(_) => "已在文件管理器中打开".to_string(),
        Err(error) => format!("打开失败：{error}"),
    }
}

fn show_toast(ui: &AppWindow, toast: &Rc<RefCell<Toast>>, text: impl Into<String>) {
    let text = text.into();
    *toast.borrow_mut() = Toast {
        text: text.clone(),
        until: Instant::now() + Duration::from_secs(4),
    };
    ui.set_toast(text.into());
}

/// Bakes the ambient background into one bitmap at startup. Stretching a texture is far cheaper
/// in the software renderer than evaluating two large radial gradients on every repaint.
fn pre_render_backdrop() -> slint::Image {
    // tmop's window backdrop: an elliptical gradient centred above the top left (18 % across,
    // 10 % above the window), hi #16213A in the middle, mid #0B0F1C at 45 % of the radius, edge
    // #070A12 from there out. The ellipse is 1200 x 700 on a 1440 x 900 window.
    const SIZE: u32 = 384;
    let hi = [0x16u8, 0x21, 0x3A];
    let mid = [0x0Bu8, 0x0F, 0x1C];
    let edge = [0x07u8, 0x0A, 0x12];
    let mix = |a: [u8; 3], b: [u8; 3], t: f32| -> [u8; 3] {
        let t = t.clamp(0.0, 1.0);
        [
            (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t) as u8,
            (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t) as u8,
            (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t) as u8,
        ]
    };
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(SIZE, SIZE);
    let pixels = buffer.make_mut_slice();
    for y in 0..SIZE {
        for x in 0..SIZE {
            let nx = x as f32 / (SIZE - 1) as f32;
            let ny = y as f32 / (SIZE - 1) as f32;
            let (cx, cy) = (0.18f32, -0.10f32);
            let (rx, ry) = (1200.0 / 1440.0, 700.0 / 900.0);
            let distance = (((nx - cx) / rx).powi(2) + ((ny - cy) / ry).powi(2)).sqrt();
            let c = if distance <= 0.45 {
                mix(hi, mid, distance / 0.45)
            } else if distance <= 1.0 {
                mix(mid, edge, (distance - 0.45) / 0.55)
            } else {
                edge
            };
            pixels[(y * SIZE + x) as usize] = slint::Rgba8Pixel { r: c[0], g: c[1], b: c[2], a: 255 };
        }
    }
    slint::Image::from_rgba8(buffer)
}

fn apply_ui(
    ui: &AppWindow,
    shared: &Arc<Mutex<crate::core::sampler::Shared>>,
    vm: &Rc<RefCell<ViewModel>>,
    process_model: &Rc<slint::VecModel<ProcessRow>>,
    toast: &Rc<RefCell<Toast>>,
) {
    let (overview, diag, system, selected, rows, chart, total, running, paused, interval_ms) = {
        let guard = shared.lock().unwrap_or_else(|error| error.into_inner());
        let diag_view = guard.diag.view();
        let overview = viewmodel::overview_ui(&guard, &diag_view);
        let diag = viewmodel::diag_ui(&diag_view, &guard);
        let system = viewmodel::system_ui(&guard);
        let selected = vm.borrow().selected(&guard);
        let rows = vm.borrow_mut().process_rows(&guard);
        let chart = vm.borrow().selected_chart();
        let running = guard
            .processes
            .iter()
            .filter(|process| process.state == crate::core::model::ProcState::Run)
            .count() as i32;
        (
            overview,
            diag,
            system,
            selected,
            rows,
            chart,
            guard.system.process_count as i32,
            running,
            diag_view.paused,
            diag_view.interval_ms,
        )
    };

    // Overview
    ui.set_cpu_pct(overview.cpu_pct);
    ui.set_mem_pct(overview.mem_pct);
    ui.set_cpu_text(overview.cpu_text.into());
    ui.set_mem_text(overview.mem_text.into());
    ui.set_disk_text(overview.disk_text.into());
    ui.set_net_text(overview.net_text.into());
    ui.set_cpu_detail(overview.cpu_detail.into());
    ui.set_mem_detail(overview.mem_detail.into());
    ui.set_disk_detail(overview.disk_detail.into());
    ui.set_net_detail(overview.net_detail.into());
    ui.set_cores(Rc::new(slint::VecModel::from(overview.cores)).into());
    ui.set_core_cells(Rc::new(slint::VecModel::from(overview.core_cells)).into());
    ui.set_core_subtitle(overview.core_subtitle.into());
    ui.set_cpu_line(overview.cpu_line.into());
    ui.set_cpu_area(overview.cpu_area.into());
    ui.set_mem_line(overview.mem_line.into());
    ui.set_mem_area(overview.mem_area.into());
    ui.set_disk_line(overview.disk_line.into());
    ui.set_disk_area(overview.disk_area.into());
    ui.set_net_line(overview.net_line.into());
    ui.set_net_area(overview.net_area.into());
    ui.set_health_score(overview.health_score);
    ui.set_health_color(overview.health_color);
    ui.set_health_title(overview.health_title.into());
    ui.set_health_detail(overview.health_detail.into());
    ui.set_ring_arc(overview.ring_arc.into());
    ui.set_top_cpu(Rc::new(slint::VecModel::from(overview.top_cpu)).into());
    ui.set_top_memory(Rc::new(slint::VecModel::from(overview.top_memory)).into());
    ui.set_top_disk(Rc::new(slint::VecModel::from(overview.top_disk)).into());
    ui.set_overview_disks(Rc::new(slint::VecModel::from(overview.overview_disks)).into());
    ui.set_overview_nets(Rc::new(slint::VecModel::from(overview.overview_nets)).into());
    ui.set_sys_os(overview.sys_os.into());
    ui.set_sys_uptime(overview.sys_uptime.into());
    ui.set_sys_procs(overview.sys_procs.into());
    ui.set_sys_frequency(overview.sys_frequency.into());

    // Processes
    if let Some(rows) = rows {
        process_model.set_vec(rows);
    }
    ui.set_process_total(total);
    ui.set_app_count(running);
    if let Some(info) = selected {
        ui.set_selected_name(info.name.into());
        ui.set_selected_exe(info.exe.into());
        ui.set_selected_cmd(info.cmd.into());
        ui.set_selected_status(info.status.into());
        ui.set_selected_user(info.user.into());
        ui.set_selected_parent(info.parent.into());
        ui.set_selected_runtime(info.runtime.into());
        ui.set_selected_cpu_text(info.cpu_text.into());
        ui.set_selected_mem_text(info.mem_text.into());
        ui.set_selected_disk_text(info.disk_text.into());
        ui.set_selected_cpu_line(chart.0.into());
        ui.set_selected_cpu_area(chart.1.into());
    } else {
        ui.set_selected_pid(-1);
        ui.set_selected_name("".into());
        ui.set_selected_exe("".into());
        ui.set_selected_cmd("".into());
        ui.set_selected_status("".into());
        ui.set_selected_user("".into());
        ui.set_selected_parent("".into());
        ui.set_selected_runtime("".into());
        ui.set_selected_cpu_text("".into());
        ui.set_selected_mem_text("".into());
        ui.set_selected_disk_text("".into());
        ui.set_selected_cpu_line("".into());
        ui.set_selected_cpu_area("".into());
    }

    // Diagnostics
    ui.set_diag_memory(Rc::new(slint::VecModel::from(diag.rows_memory)).into());
    ui.set_diag_io(Rc::new(slint::VecModel::from(diag.rows_io)).into());
    ui.set_diag_marks(Rc::new(slint::VecModel::from(diag.marks)).into());
    ui.set_diag_consumers(Rc::new(slint::VecModel::from(diag.consumers)).into());
    ui.set_diag_paused(paused);
    ui.set_diag_sample_info(diag.sample_info.into());
    ui.set_diag_verdict(diag.verdict.into());
    ui.set_diag_verdict_detail(diag.verdict_detail.into());
    ui.set_diag_verdict_color(diag.verdict_color);
    ui.set_diag_ok_count(diag.ok_count);
    ui.set_diag_warn_count(diag.warn_count);
    ui.set_diag_hot_count(diag.hot_count);
    ui.set_diag_live_cpu(diag.live_cpu.into());
    ui.set_diag_live_memory(diag.live_memory.into());
    ui.set_diag_live_disk(diag.live_disk.into());
    ui.set_diag_live_net(diag.live_net.into());

    // System
    ui.set_sys_os_name(system.os_name.into());
    ui.set_sys_os_version(system.os_version.into());
    ui.set_sys_kernel(system.kernel.into());
    ui.set_sys_host(system.host.into());
    ui.set_sys_user(system.user.into());
    ui.set_sys_cpu_brand(system.cpu_brand.into());
    ui.set_sys_arch(system.arch.into());
    ui.set_sys_physical(system.physical.into());
    ui.set_sys_logical(system.logical.into());
    ui.set_sys_mem_total(system.mem_total.into());
    ui.set_sys_mem_used(system.mem_used.into());
    ui.set_sys_mem_free(system.mem_free.into());
    ui.set_sys_swap(system.swap.into());
    ui.set_sys_mem_pct(system.mem_pct);
    ui.set_sys_swap_pct(system.swap_pct);
    ui.set_sys_uptime_long(system.uptime.into());
    ui.set_sys_boot_time(system.boot_time.into());
    ui.set_sys_process_count(system.process_count.into());
    ui.set_system_disks(Rc::new(slint::VecModel::from(system.disks)).into());
    ui.set_system_networks(Rc::new(slint::VecModel::from(system.networks)).into());

    ui.set_status_left(
        format!(
            "{} · {} 采样 · {} 个进程",
            if paused {
                "采样已暂停"
            } else {
                "实时采样中"
            },
            crate::viewmodel::format_interval(interval_ms),
            total
        )
        .into(),
    );
    ui.set_status_right("TMOP Slint v0.4.0 · GPL-3.0".into());
    ui.set_clock_time(crate::core::format::clock_now().into());

    let toast_text = {
        let toast = toast.borrow();
        if Instant::now() < toast.until {
            toast.text.clone()
        } else {
            String::new()
        }
    };
    ui.set_toast(toast_text.into());
}
