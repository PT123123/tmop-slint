//! Maps samples from `core` into the flat structures the Slint pages consume.
//!
//! Formatting, sorting, filtering and chart path generation live here, so the `.slint` files stay
//! purely declarative and the core stays UI-free.

use crate::core::diagnostics::{DiagView, MetricView};
use crate::core::format as fmt;
use crate::core::model::{HistoryPoint, ProcState, ProcessInfo, SystemDetails};
use crate::core::sampler::Shared;
use crate::{
    CoreCell, DiagConsumerRow, DiagMarkRow, DiagRow, DiskMini, DiskRow, NetMini, NetRow, ProcessRow,
    TopProcess,
};
use slint::Color;
use std::collections::{HashMap, HashSet, VecDeque};

const GREEN: Color = Color::from_rgb_u8(48, 209, 88);
const ORANGE: Color = Color::from_rgb_u8(255, 159, 10);
const RED: Color = Color::from_rgb_u8(255, 69, 58);
const PROCESS_HISTORY: usize = 60;

/// Formats a sampling interval for display: whole seconds when possible, otherwise milliseconds.
pub fn format_interval(ms: u64) -> String {
    if ms >= 1000 && ms % 1000 == 0 {
        format!("{} s", ms / 1000)
    } else {
        format!("{ms} ms")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Pid,
    User,
    Status,
    Cpu,
    Memory,
    Disk,
}

impl SortColumn {
    fn parse(value: &str) -> Self {
        match value {
            "name" => Self::Name,
            "pid" => Self::Pid,
            "user" => Self::User,
            "status" => Self::Status,
            "memory" => Self::Memory,
            "disk" => Self::Disk,
            _ => Self::Cpu,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Pid => "pid",
            Self::User => "user",
            Self::Status => "status",
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Disk => "disk",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcessFilter {
    All,
    Running,
    Sleeping,
    HighCpu,
}

impl ProcessFilter {
    fn parse(value: i32) -> Self {
        match value {
            1 => Self::Running,
            2 => Self::Sleeping,
            3 => Self::HighCpu,
            _ => Self::All,
        }
    }

    fn accepts(self, process: &ProcessInfo) -> bool {
        match self {
            Self::All => true,
            Self::Running => process.state == ProcState::Run,
            Self::Sleeping => matches!(process.state, ProcState::Sleep | ProcState::Idle),
            Self::HighCpu => process.cpu_pct >= 1.0,
        }
    }
}

pub struct ViewModel {
    pub search: String,
    pub sort: SortColumn,
    pub asc: bool,
    pub filter: ProcessFilter,
    pub selected_pid: i32,
    /// Tree view on the processes page (parent/child grouping, like the egui original).
    pub tree_mode: bool,
    collapsed: HashSet<u32>,
    /// The rows currently shown, kept for CSV export.
    last_rows: Vec<ProcessRow>,
    dirty: bool,
    last_process_seq: u64,
    process_history: HashMap<u32, VecDeque<f32>>,
}

impl Default for ViewModel {
    fn default() -> Self {
        Self {
            search: String::new(),
            sort: SortColumn::Cpu,
            asc: false,
            filter: ProcessFilter::All,
            selected_pid: -1,
            tree_mode: false,
            collapsed: HashSet::new(),
            last_rows: Vec::new(),
            dirty: true,
            last_process_seq: u64::MAX,
            process_history: HashMap::new(),
        }
    }
}

impl ViewModel {
    pub fn set_search(&mut self, text: String) {
        self.search = text;
        self.dirty = true;
    }

    pub fn set_filter(&mut self, index: i32) {
        self.filter = ProcessFilter::parse(index);
        self.dirty = true;
    }

    pub fn toggle_sort(&mut self, column: &str) {
        let column = SortColumn::parse(column);
        if self.sort == column {
            self.asc = !self.asc;
        } else {
            self.sort = column;
            self.asc = matches!(
                column,
                SortColumn::Name | SortColumn::User | SortColumn::Status
            );
        }
        self.dirty = true;
    }

    pub fn select(&mut self, pid: i32) {
        self.selected_pid = pid;
    }

    pub fn set_tree_mode(&mut self, on: bool) {
        self.tree_mode = on;
        self.dirty = true;
    }

    pub fn toggle_expand(&mut self, pid: i32) {
        if pid <= 0 {
            return;
        }
        let pid = pid as u32;
        if self.collapsed.contains(&pid) {
            self.collapsed.remove(&pid);
        } else {
            self.collapsed.insert(pid);
        }
        self.dirty = true;
    }

    /// CSV of the rows currently visible, for clipboard export.
    pub fn visible_csv(&self) -> String {
        let mut out = String::from("名称,PID,用户,状态,CPU %,内存,磁盘\n");
        for row in &self.last_rows {
            out.push_str(&format!(
                "{},{},{},{},{},{},{}\n",
                row.name,
                row.pid,
                row.user,
                row.status,
                row.cpu_text,
                row.memory_text,
                row.disk_text
            ));
        }
        out
    }

    pub fn sort_key(&self) -> &'static str {
        self.sort.key()
    }

    /// Returns rows only when something changed, so the table model is not rebuilt every tick.
    pub fn process_rows(&mut self, shared: &Shared) -> Option<Vec<ProcessRow>> {
        if !self.dirty && self.last_process_seq == shared.process_seq {
            return None;
        }

        let mut seen = HashSet::with_capacity(shared.processes.len());
        for process in &shared.processes {
            seen.insert(process.pid);
            let history = self.process_history.entry(process.pid).or_default();
            if history.len() >= PROCESS_HISTORY {
                history.pop_front();
            }
            history.push_back(process.cpu_pct);
        }
        self.process_history.retain(|pid, _| seen.contains(pid));

        let needle = self.search.trim().to_lowercase();
        let mut filtered: Vec<&ProcessInfo> = shared
            .processes
            .iter()
            .filter(|process| {
                if !self.filter.accepts(process) {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                process.name.to_lowercase().contains(&needle)
                    || process.pid.to_string().contains(&needle)
                    || process.user.to_lowercase().contains(&needle)
                    || process.exe.to_lowercase().contains(&needle)
            })
            .collect();

        filtered.sort_by(|a, b| compare_processes(a, b, self.sort, self.asc));

        let tree = self.tree_mode && needle.is_empty();
        let rows = if tree {
            self.tree_rows(&filtered)
        } else {
            filtered
                .iter()
                .map(|process| flat_row(process))
                .collect::<Vec<ProcessRow>>()
        };
        self.last_rows = rows.clone();
        self.last_process_seq = shared.process_seq;
        self.dirty = false;
        Some(rows)
    }

    /// Visible rows for tree view: sorted roots first, then children below their parent while
    /// not collapsed. Collapsed parents still show as rows with an expand chevron.
    fn tree_rows(&self, filtered: &[&ProcessInfo]) -> Vec<ProcessRow> {
        let by_pid: HashMap<u32, usize> = filtered
            .iter()
            .enumerate()
            .map(|(index, process)| (process.pid, index))
            .collect();
        let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut roots: Vec<usize> = Vec::new();
        for (index, process) in filtered.iter().enumerate() {
            match process.parent {
                Some(parent) if parent != process.pid && by_pid.contains_key(&parent) => {
                    children.entry(parent).or_default().push(index);
                }
                _ => roots.push(index),
            }
        }
        let cmp = |a: &usize, b: &usize| {
            compare_processes(filtered[*a], filtered[*b], self.sort, self.asc)
        };
        roots.sort_by(cmp);

        // Depth-first walk over per-level iterators, so an expanded child's subtree lands
        // directly below it and before the next sibling.
        let mut stack: Vec<(std::vec::IntoIter<usize>, usize)> = vec![(roots.into_iter(), 0)];
        let mut out = Vec::with_capacity(filtered.len());
        while !stack.is_empty() {
            let next = stack.last_mut().unwrap().0.next();
            let depth = stack.last().unwrap().1;
            let Some(index) = next else {
                stack.pop();
                continue;
            };
            let process = filtered[index];
            let mut kids = children.get(&process.pid).cloned().unwrap_or_default();
            let expandable = !kids.is_empty();
            let expanded = expandable && !self.collapsed.contains(&process.pid);
            out.push(process_row_of(process, depth, expandable, expanded));
            if expanded {
                kids.sort_by(cmp);
                stack.push((kids.into_iter(), depth + 1));
            }
        }
        out
    }

    pub fn selected(&self, shared: &Shared) -> Option<SelectedInfo> {
        if self.selected_pid <= 0 {
            return None;
        }
        let pid = self.selected_pid as u32;
        shared
            .processes
            .iter()
            .find(|process| process.pid == pid)
            .map(|process| {
                let (status, _) = state_label(process.state);
                SelectedInfo {
                    name: process.name.clone(),
                    exe: if process.exe.is_empty() {
                        "-".to_string()
                    } else {
                        process.exe.clone()
                    },
                    cmd: if process.cmd.is_empty() {
                        "-".to_string()
                    } else {
                        truncate(&process.cmd, 220)
                    },
                    status: status.to_string(),
                    user: if process.user.is_empty() {
                        "-".to_string()
                    } else {
                        process.user.clone()
                    },
                    parent: process
                        .parent
                        .map(|pid| pid.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    runtime: fmt::duration(process.run_time),
                    cpu_text: cpu_text(process.cpu_pct),
                    mem_text: fmt::bytes(process.memory),
                    disk_text: fmt::bytes_rate(process.disk_bps()),
                }
            })
    }

    pub fn selected_chart(&self) -> (String, String) {
        if self.selected_pid <= 0 {
            return (String::new(), String::new());
        }
        let values: Vec<f64> = self
            .process_history
            .get(&(self.selected_pid as u32))
            .map(|history| history.iter().map(|value| *value as f64).collect())
            .unwrap_or_default();
        chart_values(&values, Some(100.0))
    }
}

pub struct SelectedInfo {
    pub name: String,
    pub exe: String,
    pub cmd: String,
    pub status: String,
    pub user: String,
    pub parent: String,
    pub runtime: String,
    pub cpu_text: String,
    pub mem_text: String,
    pub disk_text: String,
}

pub struct OverviewUi {
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub cpu_text: String,
    pub mem_text: String,
    pub disk_text: String,
    pub net_text: String,
    pub cpu_detail: String,
    pub mem_detail: String,
    pub disk_detail: String,
    pub net_detail: String,
    pub cores: Vec<f32>,
    pub core_cells: Vec<CoreCell>,
    pub core_subtitle: String,
    pub cpu_line: String,
    pub cpu_area: String,
    pub mem_line: String,
    pub mem_area: String,
    pub disk_line: String,
    pub disk_area: String,
    pub net_line: String,
    pub net_area: String,
    pub health_score: i32,
    pub health_color: Color,
    pub health_title: String,
    pub health_detail: String,
    pub ring_arc: String,
    pub top_cpu: Vec<TopProcess>,
    pub top_memory: Vec<TopProcess>,
    pub top_disk: Vec<TopProcess>,
    pub overview_disks: Vec<DiskMini>,
    pub overview_nets: Vec<NetMini>,
    pub sys_os: String,
    pub sys_uptime: String,
    pub sys_procs: String,
    pub sys_frequency: String,
}

pub fn overview_ui(shared: &Shared, diag: &DiagView) -> OverviewUi {
    let snapshot = &shared.system;
    let details = &shared.details;
    let history = &shared.history;

    let (cpu_line, cpu_area) = chart(history, |p| p.cpu as f64, Some(100.0));
    let (mem_line, mem_area) = chart(history, |p| p.memory_pct as f64, Some(100.0));
    let (disk_line, disk_area) = chart(history, |p| p.disk_bps, None);
    let (net_line, net_area) = chart(history, |p| p.net_bps, None);

    let hot = diag.hot_count();
    let warn = diag.warn_count();
    let score = (100i32 - hot as i32 * 26 - warn as i32 * 10).clamp(35, 100);
    let color = if hot > 0 {
        RED
    } else if warn > 0 {
        ORANGE
    } else {
        GREEN
    };
    let title = if hot > 0 {
        format!("检测到 {hot} 项指标超阈")
    } else if warn > 0 {
        "系统有轻微压力".to_string()
    } else {
        "系统运行良好".to_string()
    };
    let busiest = shared.processes.iter().max_by(|a, b| {
        a.cpu_pct
            .partial_cmp(&b.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let detail = if hot > 0 {
        "快速采样捕获到异常，请打开诊断页查看具体指标与峰值。".to_string()
    } else if let Some(process) = busiest.filter(|p| p.cpu_pct > 25.0) {
        format!(
            "{} 是当前占用最高的进程（{}）。若操作变慢，可在进程页结束它。",
            process.name,
            cpu_text(process.cpu_pct)
        )
    } else {
        format!(
            "{} 上运行平稳，内存占用 {}，共 {} 个进程。",
            if details.os_name.is_empty() {
                "当前系统"
            } else {
                &details.os_name
            },
            fmt::percent(snapshot.mem_percent()),
            snapshot.process_count
        )
    };

    let core_count = snapshot.per_core.len().max(1);
    let columns = if core_count <= 8 {
        8
    } else if core_count <= 24 {
        12
    } else {
        16
    };
    let rows = snapshot.per_core.len().div_ceil(columns).clamp(1, 2);
    let core_cells = (0..rows * columns)
        .map(|index| {
            let usage = snapshot.per_core.get(index).copied().unwrap_or(0.0);
            CoreCell {
                index: index as i32 + 1,
                usage,
                usage_text: format!("{usage:.0}%").into(),
                row: (index / columns) as i32,
                col: (index % columns) as i32,
                active: index < snapshot.per_core.len(),
            }
        })
        .collect();

    let mut disks: Vec<&crate::core::model::DiskInfo> =
        details.disks.iter().filter(|disk| disk.total > 0).collect();
    disks.sort_by(|a, b| b.total.cmp(&a.total));
    let overview_disks = disks
        .into_iter()
        .take(3)
        .map(|disk| {
            let used = disk.total.saturating_sub(disk.available);
            let used_pct = (used as f64 / disk.total as f64 * 100.0) as f32;
            DiskMini {
                name: if disk.mount.is_empty() {
                    disk.name.clone()
                } else {
                    disk.mount.clone()
                }
                .into(),
                detail: format!(
                    "{} · {}",
                    if disk.file_system.is_empty() {
                        "-"
                    } else {
                        &disk.file_system
                    },
                    disk.kind
                )
                .into(),
                size_text: fmt::bytes(disk.total).into(),
                free_text: fmt::bytes(disk.available).into(),
                used_text: format!("{used_pct:.0}%").into(),
                used_pct,
            }
        })
        .collect();

    let mut nets: Vec<&crate::core::model::NetInfo> = snapshot.networks.iter().collect();
    nets.sort_by(|a, b| {
        (b.received_bps + b.transmitted_bps)
            .partial_cmp(&(a.received_bps + a.transmitted_bps))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let overview_nets = nets
        .into_iter()
        .take(3)
        .map(|net| NetMini {
            name: net.name.clone().into(),
            ips: summarize_ips(&net.ips).into(),
            down: fmt::bytes_rate(net.received_bps).into(),
            up: fmt::bytes_rate(net.transmitted_bps).into(),
            total: format!(
                "累计 ↓ {} · ↑ {}",
                fmt::bytes(net.total_received),
                fmt::bytes(net.total_transmitted)
            )
            .into(),
        })
        .collect();

    let freq = if snapshot.cpu_freq_mhz > 0 {
        format!("{:.2} GHz", snapshot.cpu_freq_mhz as f64 / 1000.0)
    } else {
        format!("{} 线程", details.logical_cores)
    };

    OverviewUi {
        cpu_pct: snapshot.cpu_usage,
        mem_pct: snapshot.mem_percent(),
        cpu_text: fmt::percent(snapshot.cpu_usage),
        mem_text: fmt::percent(snapshot.mem_percent()),
        disk_text: fmt::bytes_rate(snapshot.disk_bps()),
        net_text: fmt::bytes_rate(snapshot.net_bps()),
        cpu_detail: format!("{} 核心 · {freq}", snapshot.per_core.len()),
        mem_detail: format!(
            "已用 {} / {}",
            fmt::bytes(snapshot.mem_used),
            fmt::bytes(snapshot.mem_total)
        ),
        disk_detail: format!(
            "读 {} · 写 {}",
            fmt::bytes_rate(snapshot.disk_read_bps),
            fmt::bytes_rate(snapshot.disk_write_bps)
        ),
        net_detail: format!(
            "↓ {} · ↑ {}",
            fmt::bytes_rate(snapshot.net_rx_bps),
            fmt::bytes_rate(snapshot.net_tx_bps)
        ),
        cores: snapshot.per_core.clone(),
        core_cells,
        core_subtitle: format!(
            "{} 逻辑核心 · 最高 {:.0}%",
            snapshot.per_core.len(),
            snapshot.busiest_core()
        ),
        cpu_line,
        cpu_area,
        mem_line,
        mem_area,
        disk_line,
        disk_area,
        net_line,
        net_area,
        health_score: score,
        health_color: color,
        health_title: title,
        health_detail: detail,
        ring_arc: ring_arc(score),
        top_cpu: top_cpu(shared),
        top_memory: top_memory(shared),
        top_disk: top_disk(shared),
        overview_disks,
        overview_nets,
        sys_os: if details.os_name.is_empty() {
            "-".to_string()
        } else {
            details.os_name.clone()
        },
        sys_uptime: fmt::duration(snapshot.uptime),
        sys_procs: snapshot.process_count.to_string(),
        sys_frequency: format!("{} 核", snapshot.per_core.len()),
    }
}

pub struct DiagUi {
    pub rows_memory: Vec<DiagRow>,
    pub rows_io: Vec<DiagRow>,
    pub marks: Vec<DiagMarkRow>,
    pub consumers: Vec<DiagConsumerRow>,
    pub sample_info: String,
    pub verdict: String,
    pub verdict_detail: String,
    pub verdict_color: Color,
    pub ok_count: i32,
    pub warn_count: i32,
    pub hot_count: i32,
    pub live_cpu: String,
    pub live_memory: String,
    pub live_disk: String,
    pub live_net: String,
}

pub fn diag_ui(view: &DiagView, shared: &Shared) -> DiagUi {
    let rows_memory = view.memory_group().iter().map(to_diag_row).collect();
    let rows_io = view.io_group().iter().map(to_diag_row).collect();
    let marks = view
        .marks
        .iter()
        .rev()
        .take(5)
        .map(|mark| DiagMarkRow {
            label: mark.label.clone().into(),
            summary: mark.summary.clone().into(),
            detail: mark.detail.join("\n").into(),
        })
        .collect();
    let consumers = diag_consumers(shared);
    let hot = view.hot_count();
    let warn = view.warn_count();
    let ok = view.metrics.len().saturating_sub(hot + warn);
    let (verdict, base_detail, verdict_color) = if hot > 0 {
        (
            format!("检测到 {hot} 项指标超阈"),
            "查看下面标红的行，结合最大值与 P99 判断是否为持续问题。".to_string(),
            RED,
        )
    } else if warn > 0 {
        (
            format!("{warn} 项指标接近阈值"),
            "暂时没有超限，但峰值已接近阈值，建议继续观察。".to_string(),
            ORANGE,
        )
    } else {
        (
            "未发现明显瓶颈".to_string(),
            "快速采样没有捕获到内存、磁盘、CPU 或网络异常。".to_string(),
            GREEN,
        )
    };
    let verdict_detail = match view.metrics.iter().find(|metric| metric.level >= 1) {
        Some(metric) => format!("{base_detail} {}", metric.hint),
        None => base_detail,
    };
    DiagUi {
        rows_memory,
        rows_io,
        marks,
        consumers,
        sample_info: format!(
            "{} 采样 · {} 个样本 · {}",
            format_interval(view.interval_ms),
            view.sample_count,
            if view.paused {
                "已暂停"
            } else {
                "运行中"
            }
        ),
        verdict,
        verdict_detail,
        verdict_color,
        ok_count: ok as i32,
        warn_count: warn as i32,
        hot_count: hot as i32,
        live_cpu: fmt::percent(shared.system.cpu_usage),
        live_memory: fmt::percent(shared.system.mem_percent()),
        live_disk: fmt::bytes_rate(shared.system.disk_bps()),
        live_net: fmt::bytes_rate(shared.system.net_bps()),
    }
}

/// Top process groups aggregated by executable name, mirroring the egui diagnostics
/// "consumers" card: instances of the same binary are summed instead of listed separately.
fn diag_consumers(shared: &Shared) -> Vec<DiagConsumerRow> {
    #[derive(Default)]
    struct Group {
        instances: u32,
        cpu: f32,
        memory: u64,
        disk_bps: f64,
    }
    let mut groups: HashMap<&str, Group> = HashMap::new();
    for process in &shared.processes {
        let group = groups.entry(process.name.as_str()).or_default();
        group.instances += 1;
        group.cpu += process.cpu_pct;
        group.memory += process.memory;
        group.disk_bps += process.disk_bps();
    }
    let mut entries: Vec<(&str, Group)> = groups.into_iter().collect();
    entries.sort_by(|a, b| {
        b.1.cpu
            .partial_cmp(&a.1.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.memory.cmp(&a.1.memory))
    });
    entries
        .into_iter()
        .take(6)
        .map(|(name, group)| DiagConsumerRow {
            name: name.into(),
            initial: initial_of(name).into(),
            tone: tone_of(name),
            instances: group.instances as i32,
            cpu_text: cpu_text(group.cpu).into(),
            mem_text: fmt::bytes(group.memory).into(),
            disk_text: fmt::bytes_rate(group.disk_bps).into(),
            cpu: group.cpu.clamp(0.0, 100.0),
        })
        .collect()
}

pub struct SystemUi {
    pub os_name: String,
    pub os_version: String,
    pub kernel: String,
    pub host: String,
    pub user: String,
    pub cpu_brand: String,
    pub arch: String,
    pub physical: String,
    pub logical: String,
    pub mem_total: String,
    pub mem_used: String,
    pub mem_free: String,
    pub swap: String,
    pub mem_pct: f32,
    pub swap_pct: f32,
    pub uptime: String,
    pub boot_time: String,
    pub process_count: String,
    pub disks: Vec<DiskRow>,
    pub networks: Vec<NetRow>,
}

pub fn system_ui(shared: &Shared) -> SystemUi {
    let details: &SystemDetails = &shared.details;
    let snapshot = &shared.system;

    let disk_rates: HashMap<&str, (f64, f64)> = snapshot
        .disks
        .iter()
        .map(|disk| (disk.mount.as_str(), (disk.read_bps, disk.write_bps)))
        .collect();

    let disks = details
        .disks
        .iter()
        .filter(|disk| disk.total > 0)
        .map(|disk| {
            let used = disk.total.saturating_sub(disk.available);
            let used_pct = (used as f64 / disk.total as f64 * 100.0) as f32;
            let (read_bps, write_bps) = disk_rates
                .get(disk.mount.as_str())
                .copied()
                .unwrap_or((0.0, 0.0));
            DiskRow {
                name: if disk.mount.is_empty() {
                    disk.name.clone()
                } else {
                    disk.mount.clone()
                }
                .into(),
                mount: disk.name.clone().into(),
                fs: if disk.file_system.is_empty() {
                    "-".to_string()
                } else {
                    disk.file_system.clone()
                }
                .into(),
                size: fmt::bytes(disk.total).into(),
                free: fmt::bytes(disk.available).into(),
                kind: disk.kind.clone().into(),
                rate: format!(
                    "读 {} · 写 {}",
                    fmt::bytes_rate(read_bps),
                    fmt::bytes_rate(write_bps)
                )
                .into(),
                ring: ring_arc(used_pct.round() as i32).into(),
                used_pct,
            }
        })
        .collect();

    let net_rates: HashMap<&str, (f64, f64)> = snapshot
        .networks
        .iter()
        .map(|net| (net.name.as_str(), (net.received_bps, net.transmitted_bps)))
        .collect();

    let networks = details
        .networks
        .iter()
        .map(|net| {
            let (rx_bps, tx_bps) = net_rates
                .get(net.name.as_str())
                .copied()
                .unwrap_or((0.0, 0.0));
            NetRow {
                name: net.name.clone().into(),
                mac: if net.mac.is_empty() || net.mac == "00:00:00:00:00:00" {
                    "-".to_string()
                } else {
                    net.mac.clone()
                }
                .into(),
                ips: summarize_ips(&net.ips).into(),
                rx: fmt::bytes(net.total_received).into(),
                tx: fmt::bytes(net.total_transmitted).into(),
                rate: format!(
                    "↓ {} · ↑ {}",
                    fmt::bytes_rate(rx_bps),
                    fmt::bytes_rate(tx_bps)
                )
                .into(),
            }
        })
        .collect();

    let swap = if snapshot.swap_total == 0 {
        "无".to_string()
    } else {
        format!(
            "{} / {}",
            fmt::bytes(snapshot.swap_used),
            fmt::bytes(snapshot.swap_total)
        )
    };
    let swap_pct = if snapshot.swap_total == 0 {
        0.0
    } else {
        (snapshot.swap_used as f64 / snapshot.swap_total as f64 * 100.0) as f32
    };

    SystemUi {
        os_name: fallback(&details.os_name),
        os_version: fallback(&details.os_version),
        kernel: fallback(&details.kernel_version),
        host: fallback(&details.host_name),
        user: fallback(&details.user_name),
        cpu_brand: fallback(&details.cpu_brand),
        arch: fallback(&details.cpu_arch),
        physical: if details.physical_cores == 0 {
            "-".to_string()
        } else {
            details.physical_cores.to_string()
        },
        logical: if details.logical_cores == 0 {
            "-".to_string()
        } else {
            details.logical_cores.to_string()
        },
        mem_total: fmt::bytes(snapshot.mem_total),
        mem_used: fmt::bytes(snapshot.mem_used),
        mem_free: fmt::bytes(snapshot.mem_available),
        swap,
        mem_pct: snapshot.mem_percent(),
        swap_pct,
        uptime: fmt::duration(snapshot.uptime),
        boot_time: if details.boot_time == 0 {
            "-".to_string()
        } else {
            fmt::timestamp(details.boot_time)
        },
        process_count: snapshot.process_count.to_string(),
        disks,
        networks,
    }
}

/// Total ordering used for both the flat list and tree ordering, so switching views keeps
/// the chosen column meaningful.
fn compare_processes(
    a: &ProcessInfo,
    b: &ProcessInfo,
    sort: SortColumn,
    asc: bool,
) -> std::cmp::Ordering {
    let ordering = match sort {
        SortColumn::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        SortColumn::Pid => a.pid.cmp(&b.pid),
        SortColumn::User => a.user.to_lowercase().cmp(&b.user.to_lowercase()),
        SortColumn::Status => {
            let rank = |state: ProcState| match state {
                ProcState::Run => 0,
                ProcState::Sleep | ProcState::Idle => 1,
                ProcState::Unknown => 2,
                ProcState::Stop | ProcState::Suspended => 3,
                ProcState::Zombie | ProcState::Dead => 4,
            };
            rank(a.state).cmp(&rank(b.state))
        }
        SortColumn::Cpu => a
            .cpu_pct
            .partial_cmp(&b.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal),
        SortColumn::Memory => a.memory.cmp(&b.memory),
        SortColumn::Disk => a
            .disk_bps()
            .partial_cmp(&b.disk_bps())
            .unwrap_or(std::cmp::Ordering::Equal),
    };
    let ordering = if asc {
        ordering
    } else {
        ordering.reverse()
    };
    // Keep the table stable when the primary key is equal.
    ordering.then_with(|| a.pid.cmp(&b.pid))
}

fn flat_row(process: &ProcessInfo) -> ProcessRow {
    process_row_of(process, 0, false, false)
}

fn process_row_of(process: &ProcessInfo, depth: usize, expandable: bool, expanded: bool) -> ProcessRow {
    let (status, state_level) = state_label(process.state);
    ProcessRow {
        pid: process.pid as i32,
        name: process.name.clone().into(),
        initial: initial_of(&process.name).into(),
        tone: tone_of(&process.name),
        user: if process.user.is_empty() {
            "-".to_string()
        } else {
            process.user.clone()
        }
        .into(),
        status: status.into(),
        state_level,
        cpu_text: cpu_text(process.cpu_pct).into(),
        cpu: process.cpu_pct,
        memory_text: fmt::bytes(process.memory).into(),
        disk_text: fmt::bytes_rate(process.disk_bps()).into(),
        detail: detail_of(process).into(),
        depth: depth as i32,
        expandable,
        expanded,
    }
}

fn to_diag_row(metric: &MetricView) -> DiagRow {
    let samples: Vec<f64> = metric.samples.iter().map(|value| *value as f64).collect();
    let (spark, _) = chart_values(&samples, Some(metric.chart_max));
    DiagRow {
        name: metric.name.clone().into(),
        hint: metric.hint.clone().into(),
        current: metric.current.clone().into(),
        max: metric.max.clone().into(),
        p99: metric.p99.clone().into(),
        threshold: metric.threshold.clone().into(),
        crossings: metric.crossings as i32,
        level: metric.level as i32,
        level_text: match metric.level {
            2 => "超阈",
            1 => "接近",
            _ => "正常",
        }
        .into(),
        spark: spark.into(),
    }
}

fn top_cpu(shared: &Shared) -> Vec<TopProcess> {
    let mut processes: Vec<&ProcessInfo> = shared.processes.iter().collect();
    processes.sort_by(|a, b| {
        b.cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    processes
        .into_iter()
        .take(5)
        .map(|process| top_entry(process, process.cpu_pct))
        .collect()
}

fn top_memory(shared: &Shared) -> Vec<TopProcess> {
    let total = shared.system.mem_total.max(1);
    let mut processes: Vec<&ProcessInfo> = shared.processes.iter().collect();
    processes.sort_by(|a, b| b.memory.cmp(&a.memory));
    processes
        .into_iter()
        .take(5)
        .map(|process| {
            top_entry(
                process,
                (process.memory as f64 / total as f64 * 100.0) as f32,
            )
        })
        .collect()
}

fn top_disk(shared: &Shared) -> Vec<TopProcess> {
    let mut processes: Vec<&ProcessInfo> = shared.processes.iter().collect();
    processes.sort_by(|a, b| {
        b.disk_bps()
            .partial_cmp(&a.disk_bps())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let peak = processes
        .first()
        .map(|process| process.disk_bps())
        .unwrap_or(0.0)
        .max(1.0);
    processes
        .into_iter()
        .take(5)
        .map(|process| top_entry(process, (process.disk_bps() / peak * 100.0) as f32))
        .collect()
}

fn top_entry(process: &ProcessInfo, bar: f32) -> TopProcess {
    TopProcess {
        initial: initial_of(&process.name).into(),
        tone: tone_of(&process.name),
        name: process.name.clone().into(),
        detail: if process.user.is_empty() {
            short_exe(process).into()
        } else {
            process.user.clone().into()
        },
        cpu_text: cpu_text(process.cpu_pct).into(),
        memory_text: fmt::bytes(process.memory).into(),
        disk_text: fmt::bytes_rate(process.disk_bps()).into(),
        bar: bar.clamp(0.0, 100.0),
    }
}

fn chart(
    history: &VecDeque<HistoryPoint>,
    pick: impl Fn(&HistoryPoint) -> f64,
    fixed_max: Option<f64>,
) -> (String, String) {
    let values: Vec<f64> = history.iter().map(&pick).collect();
    chart_values(&values, fixed_max)
}

fn chart_values(values: &[f64], fixed_max: Option<f64>) -> (String, String) {
    const W: f64 = 1000.0;
    const H: f64 = 320.0;
    const PAD: f64 = 10.0;

    if values.is_empty() {
        return (String::new(), String::new());
    }
    let mut values = values.to_vec();
    if values.len() < 2 {
        values.push(values[0]);
    }
    let peak = values.iter().copied().fold(0.0f64, f64::max);
    let max = fixed_max.unwrap_or_else(|| (peak * 1.2).max(1.0)).max(1.0);
    let denominator = (values.len() - 1) as f64;

    let mut line = String::with_capacity(values.len() * 18);
    for (index, value) in values.iter().enumerate() {
        let x = index as f64 / denominator * W;
        let y = H - PAD - (value / max).clamp(0.0, 1.0) * (H - PAD * 2.0);
        if index == 0 {
            line.push_str(&format!("M {x:.1} {y:.1}"));
        } else {
            line.push_str(&format!(" L {x:.1} {y:.1}"));
        }
    }
    let area = format!("{line} L {W:.1} {H:.1} L 0 {H:.1} Z");
    (line, area)
}

fn ring_arc(score: i32) -> String {
    let sweep = score.clamp(0, 100) as f64 * 3.6;
    if sweep < 2.0 {
        return String::new();
    }
    let steps = 90;
    let mut path = String::with_capacity(steps * 18);
    for index in 0..=steps {
        let angle = (sweep * index as f64 / steps as f64 - 90.0).to_radians();
        let x = 50.0 + 44.0 * angle.cos();
        let y = 50.0 + 44.0 * angle.sin();
        if index == 0 {
            path.push_str(&format!("M {x:.2} {y:.2}"));
        } else {
            path.push_str(&format!(" L {x:.2} {y:.2}"));
        }
    }
    path
}

fn state_label(state: ProcState) -> (&'static str, i32) {
    match state {
        ProcState::Run => ("运行中", 0),
        ProcState::Sleep | ProcState::Idle => ("睡眠", 1),
        ProcState::Stop | ProcState::Suspended => ("已暂停", 2),
        ProcState::Zombie | ProcState::Dead => ("已退出", 2),
        ProcState::Unknown => ("未知", 1),
    }
}

fn cpu_text(value: f32) -> String {
    if value > 0.0 && value < 0.1 {
        "<0.1%".to_string()
    } else {
        format!("{value:.1}%")
    }
}

fn detail_of(process: &ProcessInfo) -> String {
    if !process.exe.is_empty() {
        truncate(&process.exe, 100)
    } else if !process.cmd.is_empty() {
        truncate(&process.cmd, 100)
    } else if !process.user.is_empty() {
        process.user.clone()
    } else {
        "-".to_string()
    }
}

fn initial_of(name: &str) -> String {
    name.chars()
        .find(|character| !character.is_whitespace())
        .map(|character| character.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

fn tone_of(name: &str) -> i32 {
    let hash = name.bytes().fold(0u32, |accumulator, byte| {
        accumulator.wrapping_mul(31).wrapping_add(byte as u32)
    });
    (hash % 5) as i32
}

fn short_exe(process: &ProcessInfo) -> String {
    std::path::Path::new(&process.exe)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "-".to_string())
}

fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn summarize_ips(ips: &[String]) -> String {
    let ipv4: Vec<&str> = ips
        .iter()
        .filter(|ip| !ip.contains(':'))
        .map(|ip| ip.as_str())
        .collect();
    let shown: Vec<&str> = if ipv4.is_empty() {
        ips.iter().take(2).map(|ip| ip.as_str()).collect()
    } else {
        ipv4.iter().take(2).copied().collect()
    };
    if shown.is_empty() {
        "-".to_string()
    } else if ips.len() > shown.len() {
        format!("{} 等 {} 个地址", shown.join(" · "), ips.len())
    } else {
        shown.join(" · ")
    }
}

fn fallback(value: &str) -> String {
    if value.trim().is_empty() {
        "-".to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::diagnostics::Diagnostics;
    use crate::core::sampler::Shared;

    fn shared_with(processes: Vec<ProcessInfo>) -> Shared {
        Shared {
            system: Default::default(),
            system_seq: 0,
            processes,
            process_seq: 1,
            details: Default::default(),
            history: Default::default(),
            diag: Diagnostics::new(2000),
            force_refresh: false,
        }
    }

    fn proc(pid: u32, parent: Option<u32>, name: &str, cpu: f32) -> ProcessInfo {
        ProcessInfo {
            pid,
            parent,
            name: name.into(),
            cpu_pct: cpu,
            ..Default::default()
        }
    }

    #[test]
    fn tree_orders_children_below_parents_and_respects_collapse() {
        let shared = shared_with(vec![
            proc(1, None, "root_a", 1.0),
            proc(2, Some(1), "child_a1", 5.0),
            proc(3, None, "root_b", 2.0),
            proc(4, Some(2), "grandchild", 9.0),
        ]);
        let mut vm = ViewModel::default();
        vm.set_tree_mode(true);

        let rows = vm.process_rows(&shared).unwrap();
        let pids: Vec<i32> = rows.iter().map(|row| row.pid).collect();
        // Roots first sorted by CPU desc, children right below their parent.
        assert_eq!(pids, vec![3, 1, 2, 4]);
        assert_eq!(rows[1].depth, 0);
        assert_eq!(rows[2].depth, 1);
        assert_eq!(rows[3].depth, 2);
        assert!(rows[1].expandable && rows[1].expanded);
        assert!(rows[2].expandable && rows[2].expanded);

        vm.toggle_expand(1);
        let rows = vm.process_rows(&shared).unwrap();
        let pids: Vec<i32> = rows.iter().map(|row| row.pid).collect();
        assert_eq!(pids, vec![3, 1]);
        assert!(!rows[1].expanded);
    }

    #[test]
    fn search_falls_back_to_flat_list() {
        let shared = shared_with(vec![
            proc(1, None, "explorer", 1.0),
            proc(2, Some(1), "notepad", 2.0),
        ]);
        let mut vm = ViewModel::default();
        vm.set_tree_mode(true);
        vm.set_search("notepad".to_string());

        let rows = vm.process_rows(&shared).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].depth, 0);
        assert!(!rows[0].expandable);
    }
}
