//! Fast bottleneck sampler statistics: rolling ring, max / P99, threshold crossings and marks.
//!
//! The sampler thread pushes one [`SystemSnapshot`] per tick (2 s by default). The statistics live
//! here, away from the UI, so the diagnostics page only reads a cheap [`DiagView`].

use crate::core::format::{bytes_rate, clock_now, percent};
use crate::core::model::SystemSnapshot;
use std::collections::VecDeque;

/// Samples kept for P99 and the little sparklines.
pub const RING_SAMPLES: usize = 2048;
/// Marks kept in memory.
pub const MARK_LIMIT: usize = 12;

const MB: f64 = 1024.0 * 1024.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Percent,
    Megabyte,
    MegabytePerSecond,
}

impl Unit {
    pub fn format(self, v: f64) -> String {
        match self {
            Unit::Percent => percent(v as f32),
            Unit::Megabyte => {
                if v >= 1024.0 {
                    format!("{:.2} GB", v / 1024.0)
                } else {
                    format!("{v:.0} MB")
                }
            }
            Unit::MegabytePerSecond => {
                if v >= 1024.0 {
                    format!("{:.2} GB/s", v / 1024.0)
                } else if v >= 1.0 {
                    format!("{v:.1} MB/s")
                } else {
                    format!("{:.0} KB/s", v * 1024.0)
                }
            }
        }
    }

    pub fn format_threshold(self, v: f64) -> String {
        match self {
            Unit::Megabyte => format!("< {}", self.format(v)),
            _ => format!("≥ {}", self.format(v)),
        }
    }
}

struct MetricDef {
    name: &'static str,
    unit: Unit,
    threshold: f64,
    high_is_bad: bool,
    hint: &'static str,
}

fn defs() -> Vec<MetricDef> {
    vec![
        MetricDef {
            name: "CPU 总占用",
            unit: Unit::Percent,
            threshold: 85.0,
            high_is_bad: true,
            hint: "持续偏高说明处理器繁忙，先找到占用最高的进程。",
        },
        MetricDef {
            name: "最忙逻辑核心",
            unit: Unit::Percent,
            threshold: 90.0,
            high_is_bad: true,
            hint: "单核跑满而总量不高，通常是单线程瓶颈。",
        },
        MetricDef {
            name: "内存占用",
            unit: Unit::Percent,
            threshold: 85.0,
            high_is_bad: true,
            hint: "接近上限时系统会开始换页，造成卡顿。",
        },
        MetricDef {
            name: "可用内存",
            unit: Unit::Megabyte,
            threshold: 1024.0,
            high_is_bad: false,
            hint: "低于 1 GB 时新程序启动可能变慢。",
        },
        MetricDef {
            name: "磁盘读取",
            unit: Unit::MegabytePerSecond,
            threshold: 200.0,
            high_is_bad: true,
            hint: "持续高读取可能是索引、杀毒或大型程序加载。",
        },
        MetricDef {
            name: "磁盘写入",
            unit: Unit::MegabytePerSecond,
            threshold: 200.0,
            high_is_bad: true,
            hint: "持续高写入可能是日志、同步或备份任务。",
        },
        MetricDef {
            name: "网络接收",
            unit: Unit::MegabytePerSecond,
            threshold: 100.0,
            high_is_bad: true,
            hint: "接收速率突然升高通常对应下载或流媒体。",
        },
        MetricDef {
            name: "网络发送",
            unit: Unit::MegabytePerSecond,
            threshold: 100.0,
            high_is_bad: true,
            hint: "发送速率异常时检查云同步或后台上传。",
        },
    ]
}

struct MetricState {
    def: MetricDef,
    current: f64,
    max: f64,
    crossings: u64,
    ring: VecDeque<f64>,
}

impl MetricState {
    fn new(def: MetricDef) -> Self {
        Self {
            def,
            current: 0.0,
            max: 0.0,
            crossings: 0,
            ring: VecDeque::with_capacity(RING_SAMPLES),
        }
    }

    fn crossed(&self, v: f64) -> bool {
        if self.def.high_is_bad {
            v >= self.def.threshold
        } else {
            v <= self.def.threshold
        }
    }

    fn level(&self) -> u8 {
        let crossing = self.crossed(self.current);
        if crossing {
            2
        } else if self.def.high_is_bad {
            if self.current >= self.def.threshold * 0.8 {
                1
            } else {
                0
            }
        } else if self.current <= self.def.threshold * 1.25 {
            1
        } else {
            0
        }
    }

    fn p99(&self) -> f64 {
        if self.ring.is_empty() {
            return 0.0;
        }
        let mut values: Vec<f64> = self
            .ring
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .collect();
        if values.is_empty() {
            return 0.0;
        }
        values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let idx = ((values.len() as f64 * 0.99) as usize).min(values.len() - 1);
        values[idx]
    }
}

#[derive(Clone, Default)]
pub struct MarkView {
    pub label: String,
    pub summary: String,
    /// One line per metric captured at mark time ("name: value").
    pub detail: Vec<String>,
}

#[derive(Clone, Default)]
pub struct MetricView {
    pub name: String,
    pub current: String,
    pub max: String,
    pub p99: String,
    pub threshold: String,
    pub crossings: u32,
    pub level: u8,
    pub hint: String,
    pub samples: Vec<f32>,
    pub chart_max: f64,
}

#[derive(Clone, Default)]
pub struct DiagView {
    pub metrics: Vec<MetricView>,
    pub marks: Vec<MarkView>,
    pub paused: bool,
    pub sample_count: u64,
    pub interval_ms: u64,
}

impl DiagView {
    /// Metrics in the memory/CPU group.
    pub fn memory_group(&self) -> &[MetricView] {
        &self.metrics[0..4.min(self.metrics.len())]
    }

    /// Metrics in the disk/network group.
    pub fn io_group(&self) -> &[MetricView] {
        let start = 4.min(self.metrics.len());
        &self.metrics[start..]
    }

    pub fn hot_count(&self) -> usize {
        self.metrics.iter().filter(|m| m.level == 2).count()
    }

    pub fn warn_count(&self) -> usize {
        self.metrics.iter().filter(|m| m.level == 1).count()
    }
}

#[derive(Clone, Copy, Default)]
pub struct LiveValues {
    pub cpu: f32,
    pub memory_pct: f32,
    pub disk_bps: f64,
    pub net_bps: f64,
}

pub struct Diagnostics {
    metrics: Vec<MetricState>,
    marks: Vec<MarkView>,
    sample_count: u64,
    paused: bool,
    interval_ms: u64,
    next_mark_id: u64,
    live: LiveValues,
}

impl Diagnostics {
    pub fn new(interval_ms: u64) -> Self {
        Self {
            metrics: defs().into_iter().map(MetricState::new).collect(),
            marks: Vec::new(),
            sample_count: 0,
            paused: false,
            interval_ms,
            next_mark_id: 1,
            live: LiveValues::default(),
        }
    }

    pub fn push(&mut self, snapshot: &SystemSnapshot) {
        let values = [
            snapshot.cpu_usage as f64,
            snapshot.busiest_core() as f64,
            snapshot.mem_percent() as f64,
            snapshot.mem_available as f64 / MB,
            snapshot.disk_read_bps / MB,
            snapshot.disk_write_bps / MB,
            snapshot.net_rx_bps / MB,
            snapshot.net_tx_bps / MB,
        ];
        self.live = LiveValues {
            cpu: snapshot.cpu_usage,
            memory_pct: snapshot.mem_percent(),
            disk_bps: snapshot.disk_bps(),
            net_bps: snapshot.net_bps(),
        };
        if self.paused {
            return;
        }
        for (metric, value) in self.metrics.iter_mut().zip(values) {
            metric.current = value;
            if value > metric.max {
                metric.max = value;
            }
            if metric.crossed(value) {
                metric.crossings += 1;
            }
            if metric.ring.len() == RING_SAMPLES {
                metric.ring.pop_front();
            }
            metric.ring.push_back(value);
        }
        self.sample_count += 1;
    }

    pub fn toggle_paused(&mut self) -> bool {
        self.paused = !self.paused;
        self.paused
    }

    pub fn clear(&mut self) {
        for metric in &mut self.metrics {
            metric.current = 0.0;
            metric.max = 0.0;
            metric.crossings = 0;
            metric.ring.clear();
        }
        self.sample_count = 0;
    }

    pub fn mark(&mut self) -> Option<MarkView> {
        let label = clock_now();
        let summary = format!(
            "CPU {} · 内存 {} · 磁盘 {} · 网络 {}",
            percent(self.live.cpu),
            percent(self.live.memory_pct),
            bytes_rate(self.live.disk_bps),
            bytes_rate(self.live.net_bps)
        );
        let id = self.next_mark_id;
        self.next_mark_id += 1;
        let detail = self
            .metrics
            .iter()
            .map(|metric| format!("{}: {}", metric.def.name, metric.def.unit.format(metric.current)))
            .collect();
        let mark = MarkView {
            label: format!("#{id}  {label}"),
            summary,
            detail,
        };
        self.marks.push(mark.clone());
        if self.marks.len() > MARK_LIMIT {
            self.marks.remove(0);
        }
        Some(mark)
    }

    pub fn view(&self) -> DiagView {
        DiagView {
            metrics: self
                .metrics
                .iter()
                .map(|m| MetricView {
                    name: m.def.name.to_string(),
                    current: m.def.unit.format(m.current),
                    max: m.def.unit.format(m.max),
                    p99: m.def.unit.format(m.p99()),
                    threshold: m.def.unit.format_threshold(m.def.threshold),
                    crossings: m.crossings.min(u32::MAX as u64) as u32,
                    level: m.level(),
                    hint: m.def.hint.to_string(),
                    samples: {
                        let start = m.ring.len().saturating_sub(48);
                        m.ring
                            .iter()
                            .skip(start)
                            .map(|value| *value as f32)
                            .collect()
                    },
                    chart_max: match m.def.unit {
                        Unit::Percent => 100.0,
                        _ => (m.def.threshold * 1.4).max(1.0),
                    },
                })
                .collect(),
            marks: self.marks.clone(),
            paused: self.paused,
            sample_count: self.sample_count,
            interval_ms: self.interval_ms,
        }
    }

    pub fn report(&self) -> String {
        let mut out = String::new();
        out.push_str("TMOP Slint 诊断报告\n");
        let interval = if self.interval_ms >= 1000 && self.interval_ms % 1000 == 0 {
            format!("{} s", self.interval_ms / 1000)
        } else {
            format!("{} ms", self.interval_ms)
        };
        out.push_str(&format!(
            "采样间隔 {} · 样本 {} · 状态 {}\n\n",
            interval,
            self.sample_count,
            if self.paused {
                "已暂停"
            } else {
                "采样中"
            }
        ));
        out.push_str(&format!(
            "{:<16}{:>12}{:>12}{:>12}{:>12}{:>8}\n",
            "指标", "当前", "最大", "P99", "阈值", "超阈"
        ));
        for m in &self.metrics {
            out.push_str(&format!(
                "{:<16}{:>12}{:>12}{:>12}{:>12}{:>8}\n",
                m.def.name,
                m.def.unit.format(m.current),
                m.def.unit.format(m.max),
                m.def.unit.format(m.p99()),
                m.def.unit.format_threshold(m.def.threshold),
                m.crossings
            ));
        }
        if !self.marks.is_empty() {
            out.push_str("\n标记:\n");
            for mark in &self.marks {
                out.push_str(&format!("- {}  {}\n", mark.label, mark.summary));
            }
        }
        out
    }
}
