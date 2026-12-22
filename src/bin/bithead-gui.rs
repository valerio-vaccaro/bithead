//! Desktop GUI: sync headers and explore the stored chain.
#![forbid(unsafe_code)]
// Do not open a console window next to the GUI in Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use bithead::announce::{self, Announcer, LANGUAGES, Language, Notify};
use bithead::chain::{ChainError, HeaderChain, HeaderInfo};
use bithead::hash::Hash256;
use bithead::params::Network;
use bithead::sync::{
    self, PeerState, Phase, SharedChain, SyncOptions, SyncStatus, format_time, lock,
};
use bithead::txoutproof::{Extraction, NodeKind, TxOutProof, TxOutProofError};
use bithead::uint::U256;
use eframe::egui::{self, Color32, RichText};
use egui_plot::{Line, Plot, PlotPoints};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const NETWORKS: [Network; 4] = [
    Network::Mainnet,
    Network::Testnet3,
    Network::Testnet4,
    Network::Signet,
];
const MAX_LOG_LINES: usize = 2000;
const RECENT_HEADERS: u32 = 100;
const CHART_POINTS: u32 = 1500;
const INTERVAL_WINDOW: u32 = 144;
const TARGET_BLOCK_SECS: f64 = 600.0;

// Palette: near-black blue-grey surfaces, one warm accent, clear status hues.
const INK: Color32 = Color32::from_rgb(10, 14, 19);
const SURFACE: Color32 = Color32::from_rgb(16, 22, 29);
const RAISED: Color32 = Color32::from_rgb(27, 37, 48);
const HOVER: Color32 = Color32::from_rgb(38, 51, 66);
const LINE: Color32 = Color32::from_rgb(43, 57, 72);
const TEXT: Color32 = Color32::from_rgb(232, 237, 242);
const MUTED: Color32 = Color32::from_rgb(148, 164, 181);
const ACCENT: Color32 = Color32::from_rgb(247, 147, 26);
const SKY: Color32 = Color32::from_rgb(66, 165, 245);
const GREEN: Color32 = Color32::from_rgb(52, 199, 123);
const AMBER: Color32 = Color32::from_rgb(245, 176, 65);
const RED: Color32 = Color32::from_rgb(239, 83, 80);
const VIOLET: Color32 = Color32::from_rgb(167, 139, 250);

/// Install the app theme on the egui context.
fn install_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = SURFACE;
    v.window_fill = SURFACE;
    v.extreme_bg_color = INK;
    v.faint_bg_color = Color32::from_rgb(21, 29, 38);
    v.override_text_color = Some(TEXT);
    v.weak_text_color = Some(MUTED);
    v.hyperlink_color = SKY;
    v.selection.bg_fill = ACCENT;
    // Selected text itself is drawn with this stroke colour: black on
    // the orange selection background, so it stays readable.
    v.selection.stroke = egui::Stroke::new(1.0, INK);
    v.window_corner_radius = egui::CornerRadius::same(10);
    v.menu_corner_radius = egui::CornerRadius::same(8);
    let widget = |bg: Color32, fg: Color32, radius: u8| egui::style::WidgetVisuals {
        bg_fill: bg,
        weak_bg_fill: bg,
        bg_stroke: egui::Stroke::new(1.0, LINE),
        corner_radius: egui::CornerRadius::same(radius),
        fg_stroke: egui::Stroke::new(1.0, fg),
        expansion: 0.0,
    };
    v.widgets.noninteractive = widget(SURFACE, MUTED, 8);
    v.widgets.inactive = widget(RAISED, TEXT, 6);
    v.widgets.hovered = widget(HOVER, TEXT, 6);
    v.widgets.active = widget(ACCENT, INK, 6);
    v.widgets.open = widget(HOVER, TEXT, 6);
    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.window_margin = egui::Margin::same(10);
    });
}

/// Colour of a log line, by the severity words it carries.
fn log_color(line: &str) -> Color32 {
    let lower = line.to_ascii_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| lower.contains(k));
    if has(&["cannot", "failed", "error", "invalid", "fork"]) {
        RED
    } else if has(&["warning", "discarding", "rewriting", "retrying", "no peer"]) {
        AMBER
    } else if has(&["ready", "synced", "new tip", "connected", "starting"]) {
        GREEN
    } else {
        MUTED
    }
}

/// A small rounded status chip with a coloured dot and label.
fn chip(ui: &mut egui::Ui, text: &str, color: Color32, pulse: f32) {
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(
            color.r(),
            color.g(),
            color.b(),
            26,
        ))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                let radius = 3.2 + pulse * 1.1;
                ui.painter().circle_filled(dot.center(), radius, color);
                ui.label(RichText::new(text).color(color).strong().size(12.0));
            });
        });
}

/// Data directory from `-d`/`--datadir`, or the default (`~/.bithead`).
fn initial_datadir() -> String {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-h" || arg == "--help" {
            println!(
                "bithead-gui - Bitcoin block header sync (GUI)\n\nUSAGE:\n    bithead-gui [OPTIONS]\n\nOPTIONS:\n    -d, --datadir <DIR>        Directory for header storage  [default: ~/.bithead]\n    --peers <N>, --max-peers <N> Max peers connected in parallel  [default: 8]\n    --tab <TAB>                Start on a tab: header | txoutproof | charts | peers\n    --txproof <HEX>            Fill (and validate) a txoutproof on startup\n    --screenshot <PATH.png>    Save a PNG screenshot after loading, then exit\n    --screenshot-delay <SECS>  Delay before the screenshot [default: 8]\n    --screenshot-scroll <PX>   Charts scroll offset for the screenshot\n    -h, --help                 Print this help\n"
            );
            std::process::exit(0);
        } else if arg == "-d" || arg == "--datadir" {
            if let Some(dir) = args.next() {
                return dir;
            }
        } else if let Some(dir) = arg.strip_prefix("--datadir=") {
            return dir.to_string();
        }
    }
    bithead::default_datadir().to_string_lossy().into_owned()
}

/// Max simultaneous peers from `--peers`/`--max-peers`, or the default.
fn initial_max_peers() -> String {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--peers" || arg == "--max-peers" {
            if let Some(n) = args.next() {
                return n;
            }
        } else if let Some(n) = arg
            .strip_prefix("--peers=")
            .or_else(|| arg.strip_prefix("--max-peers="))
        {
            return n.to_string();
        }
    }
    bithead::node::DEFAULT_PEERS.to_string()
}

/// Starting tab from `--tab`, or the header tab.
fn initial_tab() -> Tab {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = if arg == "--tab" {
            args.next()
        } else {
            arg.strip_prefix("--tab=").map(str::to_string)
        };
        if let Some(value) = value {
            return match value.to_ascii_lowercase().as_str() {
                "txoutproof" | "tx-out-proof" | "proof" => Tab::TxOutProof,
                "charts" => Tab::Charts,
                "peers" => Tab::Peers,
                _ => Tab::Header,
            };
        }
    }
    Tab::Header
}

/// Preset txoutproof hex from `--txproof`, if given.
fn initial_txproof() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--txproof" {
            return args.next();
        } else if let Some(hex) = arg.strip_prefix("--txproof=") {
            return Some(hex.to_string());
        }
    }
    None
}

/// A requested startup screenshot (see `--screenshot`).
struct ScreenshotJob {
    path: String,
    delay: Duration,
    scroll: Option<f32>,
}

/// Screenshot options from `--screenshot[=PATH]`, `--screenshot-delay`
/// and `--screenshot-scroll`; `None` unless `--screenshot` is given.
fn initial_screenshot() -> Option<ScreenshotJob> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut path = None;
    let mut delay_secs = 8.0f32;
    let mut scroll = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let inline = |name: &str| arg.strip_prefix(&format!("{}=", name)).map(str::to_string);
        if arg == "--screenshot" {
            i += 1;
            path = args.get(i).cloned();
        } else if let Some(p) = inline("--screenshot") {
            path = Some(p);
        } else if arg == "--screenshot-delay" {
            i += 1;
            delay_secs = args
                .get(i)
                .and_then(|v| v.parse().ok())
                .unwrap_or(delay_secs);
        } else if let Some(v) = inline("--screenshot-delay") {
            delay_secs = v.parse().unwrap_or(delay_secs);
        } else if arg == "--screenshot-scroll" {
            i += 1;
            scroll = args.get(i).and_then(|v| v.parse().ok());
        } else if let Some(v) = inline("--screenshot-scroll") {
            scroll = v.parse().ok();
        }
        i += 1;
    }
    path.map(|path| ScreenshotJob {
        path,
        delay: Duration::from_secs_f32(delay_secs.max(0.0)),
        scroll,
    })
}

fn main() -> eframe::Result {
    let datadir = initial_datadir();
    let max_peers = initial_max_peers();
    let tab = initial_tab();
    let txproof = initial_txproof();
    let screenshot = initial_screenshot();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("BitHead")
        .with_inner_size([1200.0, 800.0])
        .with_min_inner_size([800.0, 500.0]);
    if screenshot.is_some() {
        // Paint off-screen: a pending screenshot still renders a frame,
        // without popping a window up on the user's desktop.
        viewport = viewport.with_visible(false);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "BitHead",
        options,
        Box::new(move |cc| {
            Ok(Box::new(App::new(
                cc,
                datadir.clone(),
                max_peers.clone(),
                tab,
                txproof.clone(),
                screenshot,
            )))
        }),
    )
}

enum ChainSlot {
    Loading(JoinHandle<Result<HeaderChain, ChainError>>),
    Ready(SharedChain),
    Failed(String),
}

struct SyncRunner {
    opts: SyncOptions,
    handle: JoinHandle<Result<(), ChainError>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Header,
    TxOutProof,
    Charts,
    Peers,
}

/// Reset the plot's zoom and pan when `reset` is set (used by the Reset zoom button).
fn with_reset(plot: Plot<'_>, reset: bool) -> Plot<'_> {
    if reset { plot.reset() } else { plot }
}

/// Coordinates of a plot hover position, whichever kind it is.
fn hover_xy(pos: &egui_plot::HoverPosition<'_>) -> (f64, f64) {
    match pos {
        egui_plot::HoverPosition::NearDataPoint { position, .. }
        | egui_plot::HoverPosition::Elsewhere { position } => (position.x, position.y),
    }
}

/// A chart plot with area zoom configured. With `area_zoom`, left-drag draws
/// the zoom rectangle; otherwise left-drag pans and right-drag draws it.
/// Only the x-axis zooms: the y-axis is fitted automatically to the visible
/// x-range by [`fit_y_to_visible`], so a zoomed area always fills the height.
/// Scroll-wheel page scrolling stays with the surrounding scroll area.
fn chart_plot(name: &str, area_zoom: bool, reset: bool, width: f32, height: f32) -> Plot<'_> {
    let plot = Plot::new(name)
        .width(width)
        .height(height)
        .allow_scroll(false)
        .allow_zoom(egui::Vec2b::new(true, false))
        .allow_boxed_zoom(true)
        .boxed_zoom_pointer_button(if area_zoom {
            egui::PointerButton::Primary
        } else {
            egui::PointerButton::Secondary
        })
        .allow_drag(egui::Vec2b::new(!area_zoom, false))
        .auto_bounds(egui::Vec2b::new(true, true));
    with_reset(plot, reset)
}

/// Y range covering every point of `series` inside `min_x..=max_x`, plus any
/// `extra` reference values (for example a target line), padded for headroom.
fn visible_y_range(
    series: &[&[[f64; 2]]],
    min_x: f64,
    max_x: f64,
    extra: &[f64],
) -> Option<(f64, f64)> {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for points in series {
        for p in *points {
            if p[0] >= min_x && p[0] <= max_x && p[1].is_finite() {
                min = min.min(p[1]);
                max = max.max(p[1]);
            }
        }
    }
    for y in extra {
        min = min.min(*y);
        max = max.max(*y);
    }
    if !min.is_finite() || !max.is_finite() {
        return None;
    }
    if min == max {
        min -= 1.0;
        max += 1.0;
    } else {
        let pad = (max - min) * 0.08;
        min -= pad;
        max += pad;
    }
    Some((min, max))
}

/// Fit the y-axis to the data visible in the plot's current x-range. Uses
/// last frame's bounds, so the fit settles one frame after an x-zoom.
fn fit_y_to_visible(plot: &mut egui_plot::PlotUi, series: &[&[[f64; 2]]], extra: &[f64]) {
    let range = plot.plot_bounds().range_x();
    if let Some((min, max)) = visible_y_range(series, *range.start(), *range.end(), extra) {
        plot.set_plot_bounds_y(min..=max);
    }
}

/// Grey vertical line at the first block of each year (height-based charts).
fn year_lines(plot: &mut egui_plot::PlotUi, stats: &Stats) {
    for (height, year, _) in &stats.years {
        plot.vline(
            egui_plot::VLine::new(year.to_string(), *height as f64)
                .color(Color32::from_rgba_unmultiplied(160, 160, 160, 110))
                .width(1.0f32),
        );
    }
}

/// Grey vertical line at 1 Jan of each year (the blocks-per-day chart).
fn year_lines_by_day(plot: &mut egui_plot::PlotUi, stats: &Stats) {
    for (_, year, day) in &stats.years {
        plot.vline(
            egui_plot::VLine::new(year.to_string(), *day)
                .color(Color32::from_rgba_unmultiplied(160, 160, 160, 110))
                .width(1.0f32),
        );
    }
}

/// Hashrate estimation windows in blocks, with a label and a plot colour.
const HASHRATE_WINDOWS: [(u32, &str, Color32); 3] = [
    (144, "144 blocks (~1 day)", Color32::from_rgb(230, 140, 40)),
    (
        1008,
        "1008 blocks (~1 week)",
        Color32::from_rgb(60, 160, 230),
    ),
    (
        2016,
        "2016 blocks (1 retarget period)",
        Color32::from_rgb(120, 200, 110),
    ),
];

/// Series for the Charts tab, all derived from the stored headers.
#[derive(Clone, Default)]
struct Stats {
    /// (height, raw difficulty)
    difficulty: Vec<[f64; 2]>,
    /// (first height of the year, year, days since epoch of 1 Jan of that year)
    years: Vec<(u32, u32, f64)>,
    /// (height, average seconds per block over the last INTERVAL_WINDOW blocks)
    interval: Vec<[f64; 2]>,
    /// One series per HASHRATE_WINDOWS entry: (height, log10 of hashrate in H/s)
    hashrate: Vec<Vec<[f64; 2]>>,
    /// (height where the new difficulty starts, % change in difficulty)
    retarget: Vec<[f64; 2]>,
    /// (height, log2 of cumulative chainwork)
    cumulative_work: Vec<[f64; 2]>,
    /// (days since 1970-01-01 UTC, blocks timestamped that day)
    per_day: Vec<[f64; 2]>,
}

fn build_stats(chain: &HeaderChain) -> Stats {
    let tip = chain.height();
    let step = (tip / CHART_POINTS).max(1);
    let samples: Vec<u32> = (1..=tip)
        .step_by(step as usize)
        .chain(std::iter::once(tip))
        .filter(|&h| h > 0)
        .collect();

    let mut stats = Stats {
        hashrate: vec![Vec::new(); HASHRATE_WINDOWS.len()],
        ..Default::default()
    };
    for h in samples {
        let Some(cur) = chain.get(h) else { continue };
        let t = cur.header.time as f64;
        stats.difficulty.push([h as f64, cur.header.difficulty()]);
        stats
            .cumulative_work
            .push([h as f64, cur.chainwork.to_f64().log2()]);

        if let Some(base) = chain.get(h - h.min(INTERVAL_WINDOW)) {
            let window = h.min(INTERVAL_WINDOW) as f64;
            stats
                .interval
                .push([h as f64, (t - base.header.time as f64) / window]);
        }

        // Work added over the window ≈ expected hashes; divide by elapsed time.
        for (series, (window, _, _)) in stats.hashrate.iter_mut().zip(HASHRATE_WINDOWS) {
            if h < window {
                continue;
            }
            let Some(base) = chain.get(h - window) else {
                continue;
            };
            let dt = t - base.header.time as f64;
            if dt <= 0.0 {
                continue;
            }
            let work = (cur.chainwork - base.chainwork).to_f64();
            if work > 0.0 {
                series.push([h as f64, work.log10() - dt.log10()]);
            }
        }
    }

    // Difficulty change at each retarget: expected period duration vs. actual.
    let interval = chain.params().difficulty_adjustment_interval();
    let expected = interval as f64 * TARGET_BLOCK_SECS;
    for p in 1..=(tip + 1) / interval {
        let (Some(first), Some(last)) =
            (chain.get((p - 1) * interval), chain.get(p * interval - 1))
        else {
            continue;
        };
        let span = last.header.time as f64 - first.header.time as f64;
        if span > 0.0 {
            stats
                .retarget
                .push([(p * interval) as f64, (expected / span - 1.0) * 100.0]);
        }
    }

    let mut days: std::collections::BTreeMap<u32, u32> = std::collections::BTreeMap::new();
    // First block of each year, for the vertical year separators. Block times
    // are close to height order, so the first header past 1 Jan marks the year.
    let mut next_year = chain.get(0).map(|g| year_of_time(g.header.time) + 1);
    for h in 0..=tip {
        if let Some(i) = chain.get(h) {
            *days.entry(i.header.time / 86_400).or_default() += 1;
            if let Some(year) = next_year {
                if i.header.time as i64 >= days_from_civil(year as i64, 1, 1) * 86_400 {
                    stats
                        .years
                        .push((h, year, days_from_civil(year as i64, 1, 1) as f64));
                    next_year = Some(year + 1);
                }
            }
        }
    }
    stats.per_day = days
        .into_iter()
        .map(|(d, n)| [d as f64, n as f64])
        .collect();
    stats
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Calendar year of a unix timestamp, from its formatted UTC date.
fn year_of_time(ts: u32) -> u32 {
    format_time(ts)[..4].parse().unwrap_or(1970)
}

/// CSV contents for every chart series, as (file name, contents) pairs.
fn chart_csvs(stats: &Stats) -> Vec<(&'static str, String)> {
    fn rows(header: &str, points: &[[f64; 2]]) -> String {
        let mut out = String::from(header);
        out.push('\n');
        for p in points {
            out.push_str(&format!("{},{}\n", p[0] as u64, p[1]));
        }
        out
    }
    // Merge the hashrate windows onto shared height rows.
    let mut hashrate: std::collections::BTreeMap<u64, [Option<f64>; 3]> = Default::default();
    for (w, series) in stats.hashrate.iter().enumerate() {
        for p in series {
            hashrate.entry(p[0] as u64).or_default()[w] = Some(10f64.powf(p[1]));
        }
    }
    let mut hashrate_csv = String::from(
        "height,hashrate_144_blocks_hs,hashrate_1008_blocks_hs,hashrate_2016_blocks_hs\n",
    );
    for (height, values) in &hashrate {
        let cell = |v: Option<f64>| v.map(|x| x.to_string()).unwrap_or_default();
        hashrate_csv.push_str(&format!(
            "{},{},{},{}\n",
            height,
            cell(values[0]),
            cell(values[1]),
            cell(values[2])
        ));
    }
    let mut per_day_csv = String::from("date,blocks\n");
    for p in &stats.per_day {
        let date = &format_time((p[0] as u32).saturating_mul(86_400))[..10];
        per_day_csv.push_str(&format!("{},{}\n", date, p[1] as u64));
    }
    let mut years_csv = String::from("year,first_height,date\n");
    for (height, year, day) in &stats.years {
        let date = &format_time((*day as u32).saturating_mul(86_400))[..10];
        years_csv.push_str(&format!("{},{},{}\n", year, height, date));
    }
    vec![
        (
            "difficulty.csv",
            rows("height,difficulty", &stats.difficulty),
        ),
        (
            "block_interval.csv",
            rows("height,seconds_per_block", &stats.interval),
        ),
        ("hashrate.csv", hashrate_csv),
        (
            "retarget.csv",
            rows("height,difficulty_change_percent", &stats.retarget),
        ),
        (
            "cumulative_work.csv",
            rows("height,log2_chainwork", &stats.cumulative_work),
        ),
        ("blocks_per_day.csv", per_day_csv),
        ("years.csv", years_csv),
    ]
}

/// Write every chart series as a CSV file in `dir`, creating it if needed.
fn export_charts(stats: &Stats, dir: &std::path::Path) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    let mut written = Vec::new();
    for (name, contents) in chart_csvs(stats) {
        let path = dir.join(name);
        std::fs::write(&path, contents)
            .map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
        written.push(path);
    }
    Ok(written)
}

/// Compact duration: `45s`, `3m 05s`, `2h 10m`, `1d 3h`.
fn fmt_age(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h {:02}m", secs / 3600, secs % 3600 / 60)
    } else {
        format!("{}d {}h", secs / 86_400, secs % 86_400 / 3600)
    }
}

fn fmt_hashrate(h: f64) -> String {
    const UNITS: [&str; 8] = [
        "H/s", "kH/s", "MH/s", "GH/s", "TH/s", "PH/s", "EH/s", "ZH/s",
    ];
    let mut v = h;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{:.2} {}", v, UNITS[i])
}

struct App {
    network: Network,
    datadir: String,
    /// Maximum simultaneous peers, as text (default `8`, not a ceiling).
    max_peers: String,
    notify: Notify,
    lang: &'static Language,
    slot: ChainSlot,
    runner: Option<SyncRunner>,
    /// Start sync as soon as the header store finishes loading.
    auto_start_on_load: bool,
    status: SyncStatus,
    logs: Arc<Mutex<VecDeque<String>>>,

    query: String,
    query_error: Option<String>,
    txproof_input: String,
    txproof_error: Option<String>,
    txproof_view: Option<TxProofView>,
    /// A `--txproof` preset still waiting for the chain to load.
    txproof_preset_pending: bool,
    screenshot_path: Option<String>,
    screenshot_at: Option<Instant>,
    screenshot_requested: bool,
    screenshot_scroll: Option<f32>,
    selected: Option<u32>,
    follow_tip: bool,
    tab: Tab,

    chart_log: bool,
    /// Left-drag selects an area to zoom into, instead of panning.
    area_zoom: bool,
    /// Result of the last CSV export, shown in the Charts tab.
    export_msg: Option<Result<String, String>>,

    stats: Option<Stats>,
    stats_height: Option<u32>,
    stats_built: Instant,
}

impl App {
    fn new(
        cc: &eframe::CreationContext,
        datadir: String,
        max_peers: String,
        tab: Tab,
        txproof_preset: Option<String>,
        screenshot: Option<ScreenshotJob>,
    ) -> App {
        install_theme(&cc.egui_ctx);
        let logs = Arc::new(Mutex::new(VecDeque::new()));
        let sink_logs = Arc::clone(&logs);
        let ctx = cc.egui_ctx.clone();
        sync::set_log_sink(move |line| {
            println!("{}", line);
            let mut l = lock(&sink_logs);
            l.push_back(line.to_string());
            while l.len() > MAX_LOG_LINES {
                l.pop_front();
            }
            ctx.request_repaint();
        });

        let (screenshot_path, screenshot_at, screenshot_scroll) = match &screenshot {
            Some(job) => (
                Some(job.path.clone()),
                Some(Instant::now() + job.delay),
                job.scroll,
            ),
            None => (None, None, None),
        };
        let network = Network::Mainnet;
        App {
            slot: Self::load(network, &datadir),
            network,
            datadir,
            max_peers,
            notify: Notify::Both,
            lang: Language::by_code("en").unwrap(),
            runner: None,
            auto_start_on_load: true,
            status: SyncStatus::default(),
            logs,
            query: String::new(),
            query_error: None,
            screenshot_path,
            screenshot_at,
            screenshot_requested: false,
            screenshot_scroll,
            txproof_preset_pending: txproof_preset.is_some(),
            txproof_input: txproof_preset.unwrap_or_default(),
            txproof_error: None,
            txproof_view: None,
            selected: None,
            follow_tip: true,
            tab,
            chart_log: true,
            area_zoom: true,
            export_msg: None,
            stats: None,
            stats_height: None,
            stats_built: Instant::now(),
        }
    }

    fn load(network: Network, datadir: &str) -> ChainSlot {
        sync::log(&format!(
            "opening {} header store (verifying all stored headers)…",
            network
        ));
        let dir = PathBuf::from(datadir);
        ChainSlot::Loading(thread::spawn(move || {
            HeaderChain::open(network.params(), &dir)
        }))
    }

    fn reload(&mut self) {
        self.auto_start_on_load = true;
        self.slot = Self::load(self.network, &self.datadir);
        self.selected = None;
        self.follow_tip = true;
        self.stats = None;
        self.stats_height = None;
        self.status = SyncStatus::default();
    }

    fn chain(&self) -> Option<&SharedChain> {
        match &self.slot {
            ChainSlot::Ready(c) => Some(c),
            _ => None,
        }
    }

    fn running(&self) -> bool {
        self.runner.is_some()
    }

    fn start_sync(&mut self) {
        let Some(chain) = self.chain().cloned() else {
            return;
        };
        if self.notify.speech() && announce::speech_engine().is_none() {
            sync::log(
                "warning: no speech engine found (install piper, pico2wave, espeak-ng or speech-dispatcher); announcing without speech",
            );
        } else if self.notify.speech() {
            sync::log(&format!(
                "speech voice: {}",
                announce::describe_voice(self.lang)
            ));
        }
        let peers = match self
            .max_peers
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
        {
            Some(n) => bithead::node::effective_peers(n),
            None => {
                sync::log(&format!(
                    "invalid max peers '{}', using default {}",
                    self.max_peers,
                    bithead::node::DEFAULT_PEERS
                ));
                bithead::node::DEFAULT_PEERS
            }
        };
        let opts = SyncOptions {
            peers,
            announce: Announcer::new(self.notify, self.lang),
            ..Default::default()
        };
        let thread_opts = opts.clone();
        sync::log(&format!("starting {} sync", self.network));
        let handle = thread::spawn(move || bithead::node::run(&chain, Vec::new(), &thread_opts));
        self.runner = Some(SyncRunner { opts, handle });
    }

    fn stop_sync(&mut self) {
        if let Some(r) = &self.runner {
            r.opts
                .stop
                .store(true, std::sync::atomic::Ordering::Relaxed);
            sync::log("stopping sync…");
        }
    }

    /// Advance background work: finished loads and sync threads.
    fn poll_background(&mut self) {
        if let ChainSlot::Loading(h) = &self.slot {
            if h.is_finished() {
                let ChainSlot::Loading(h) =
                    std::mem::replace(&mut self.slot, ChainSlot::Failed(String::new()))
                else {
                    unreachable!()
                };
                self.slot = match h.join() {
                    Ok(Ok(chain)) => {
                        sync::log(&format!(
                            "loaded {} headers, tip {} at height {}",
                            chain.height() + 1,
                            chain.tip_hash(),
                            chain.height()
                        ));
                        ChainSlot::Ready(Arc::new(Mutex::new(chain)))
                    }
                    Ok(Err(e)) => {
                        sync::log(&format!("cannot open header store: {}", e));
                        ChainSlot::Failed(e.to_string())
                    }
                    Err(_) => ChainSlot::Failed("loader thread panicked".into()),
                };
                if self.txproof_preset_pending && matches!(self.slot, ChainSlot::Ready(_)) {
                    self.txproof_preset_pending = false;
                    self.run_txproof();
                }
                // Launch path: begin syncing without waiting for a click.
                // The flag is consumed here, so a manual Stop is not undone.
                if self.auto_start_on_load && matches!(self.slot, ChainSlot::Ready(_)) {
                    self.auto_start_on_load = false;
                    self.start_sync();
                }
            }
        }

        if let Some(r) = &self.runner {
            self.status = lock(&r.opts.status).clone();
            if r.handle.is_finished() {
                let r = self.runner.take().unwrap();
                match r.handle.join() {
                    Ok(Ok(())) => sync::log("sync stopped"),
                    Ok(Err(e)) => sync::log(&format!("sync failed: {}", e)),
                    Err(_) => sync::log("sync thread panicked"),
                }
                self.status.phase = Phase::Stopped;
                self.status.peer = None;
            }
        }
    }

    fn run_query(&mut self) {
        self.query_error = None;
        let Some(chain) = self.chain().cloned() else {
            return;
        };
        let chain = lock(&chain);
        let q = self.query.trim().to_string();
        let q = q.as_str();
        let found = if q.eq_ignore_ascii_case("tip") || q.is_empty() {
            Some(chain.height())
        } else if let Ok(h) = q.parse::<u32>() {
            if h <= chain.height() { Some(h) } else { None }
        } else if let Some(hash) = Hash256::from_hex(q) {
            chain.height_of(&hash)
        } else {
            self.query_error = Some("enter a height, a 64-character block hash, or \"tip\"".into());
            return;
        };
        match found {
            Some(h) => {
                drop(chain);
                self.select(h);
            }
            None => self.query_error = Some(format!("no header {} in the best chain", q)),
        }
    }

    fn select(&mut self, height: u32) {
        self.selected = Some(height);
        self.follow_tip = false;
        self.query_error = None;
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_background();
        if !self.screenshot_requested
            && let (Some(path), Some(at)) = (&self.screenshot_path, self.screenshot_at)
            && Instant::now() >= at
        {
            self.screenshot_requested = true;
            let path = path.clone();
            ui.ctx().request_screenshot(move |image| {
                if let Err(e) = write_png(&path, &image) {
                    eprintln!("screenshot: cannot write {}: {}", path, e);
                    std::process::exit(1);
                }
                std::process::exit(0);
            });
        }
        let busy = self.running() || matches!(self.slot, ChainSlot::Loading(_));
        ui.ctx()
            .request_repaint_after(Duration::from_millis(if busy { 100 } else { 1000 }));

        // Snapshot chain data so the lock isn't held while drawing.
        let snapshot = self.chain().cloned().map(|c| {
            let c = lock(&c);
            let tip = c.height();
            if self.follow_tip {
                self.selected = Some(tip);
            }
            let selected = self.selected.and_then(|h| c.get(h.min(tip)));
            let next = self.selected.and_then(|h| c.get(h + 1)).map(|i| i.hash);
            let recent: Vec<HeaderInfo> = (tip.saturating_sub(RECENT_HEADERS - 1)..=tip)
                .rev()
                .filter_map(|h| c.get(h))
                .collect();
            let stats_stale = self.stats_height != Some(tip)
                && (self.stats.is_none() || self.stats_built.elapsed() > Duration::from_secs(3));
            if self.tab == Tab::Charts && stats_stale {
                self.stats = Some(build_stats(&c));
                self.stats_height = Some(tip);
                self.stats_built = Instant::now();
            }
            Snapshot {
                tip: c.get(tip).unwrap(),
                selected,
                next,
                recent,
                path: c.path().display().to_string(),
            }
        });

        self.top_bar(ui, snapshot.as_ref());
        self.log_panel(ui);
        if let Some(s) = &snapshot {
            self.recent_panel(ui, s);
        }
        egui::CentralPanel::default().show(ui, |ui| match (&self.slot, &snapshot) {
            (ChainSlot::Loading(_), _) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Loading and verifying {} headers…", self.network));
                });
            }
            (ChainSlot::Failed(e), _) => {
                ui.colored_label(Color32::RED, format!("Cannot open header store: {}", e));
            }
            (ChainSlot::Ready(_), Some(s)) => {
                let s = s.clone();
                self.explorer(ui, &s);
            }
            _ => {}
        });
    }
}

#[derive(Clone)]
struct Snapshot {
    tip: HeaderInfo,
    selected: Option<HeaderInfo>,
    next: Option<Hash256>,
    recent: Vec<HeaderInfo>,
    path: String,
}

/// A parsed txoutproof with its extraction and chain validation, as
/// shown in the TxOutProof tab. `block` is the matching current-chain
/// header, when the recomputed Merkle root was found in it.
struct TxProofView {
    raw: Vec<u8>,
    /// Present when the input was a full `merkleblock`.
    header: Option<bithead::header::BlockHeader>,
    proof: TxOutProof,
    extraction: Result<Extraction, TxOutProofError>,
    block: Option<HeaderInfo>,
}

impl App {
    fn top_bar(&mut self, ui: &mut egui::Ui, snap: Option<&Snapshot>) {
        egui::Panel::top("controls").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                // Brand mark: an orange tile with the Bitcoin sign.
                let (tile, _) =
                    ui.allocate_exact_size(egui::vec2(30.0, 30.0), egui::Sense::hover());
                ui.painter().rect_filled(tile, 7.0, ACCENT);
                ui.painter().text(
                    tile.center(),
                    egui::Align2::CENTER_CENTER,
                    "B",
                    egui::FontId::proportional(19.0),
                    INK,
                );
                ui.horizontal(|ui| {
                    ui.label(RichText::new("BitHead").strong().color(MUTED).size(17.0));
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .color(MUTED)
                            .size(13.0),
                    );
                });
                ui.separator();
                let running = self.running();
                ui.add_enabled_ui(!running, |ui| {
                    let before = self.network;
                    egui::ComboBox::from_id_salt("network")
                        .selected_text(self.network.name())
                        .show_ui(ui, |ui| {
                            for n in NETWORKS {
                                ui.selectable_value(&mut self.network, n, n.name());
                            }
                        });
                    if self.network != before {
                        self.reload();
                    }
                    ui.label("Data dir");
                    let r =
                        ui.add(egui::TextEdit::singleline(&mut self.datadir).desired_width(140.0));
                    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        self.reload();
                    }
                    ui.label("Max peers");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.max_peers)
                            .hint_text("8")
                            .desired_width(48.0),
                    );
                    ui.separator();
                    let mut sound = self.notify.sound();
                    let mut speech = self.notify.speech();
                    let sound_changed = ui.checkbox(&mut sound, "Sound").changed();
                    let speech_changed = ui.checkbox(&mut speech, "Speech").changed();
                    if sound_changed || speech_changed {
                        self.notify = match (sound, speech) {
                            (true, true) => Notify::Both,
                            (true, false) => Notify::Sound,
                            (false, true) => Notify::Speech,
                            (false, false) => Notify::Off,
                        };
                    }
                    egui::ComboBox::from_id_salt("lang")
                        .selected_text(self.lang.name)
                        .show_ui(ui, |ui| {
                            for l in LANGUAGES {
                                ui.selectable_value(&mut self.lang, l, l.name);
                            }
                        });
                });
                let ready = self.chain().is_some();
                if running {
                    let stopping = self.runner.as_ref().is_some_and(|r| r.opts.stopped());
                    if ui
                        .add_enabled(
                            !stopping,
                            egui::Button::new(RichText::new("Stop sync").strong())
                                .fill(Color32::from_rgb(96, 38, 36)),
                        )
                        .clicked()
                    {
                        self.stop_sync();
                    }
                } else if ui
                    .add_enabled(
                        ready,
                        egui::Button::new(RichText::new("Start sync").strong().color(INK))
                            .fill(ACCENT),
                    )
                    .clicked()
                {
                    self.start_sync();
                }
            });
            ui.add_space(2.0);

            if let Some(s) = snap {
                ui.horizontal(|ui| {
                    let (txt, color) = match (self.running(), self.status.phase) {
                        (false, _) => ("idle", MUTED),
                        (true, Phase::Connecting) | (true, Phase::Idle) => ("connecting", AMBER),
                        (true, Phase::Syncing) => ("syncing", SKY),
                        (true, Phase::Synced) => ("synced · following", GREEN),
                        (true, Phase::Stopped) => ("stopping", MUTED),
                    };
                    // The status dot breathes while we are actively syncing.
                    let active = self.running()
                        && matches!(self.status.phase, Phase::Connecting | Phase::Syncing);
                    let pulse = if active {
                        (ui.ctx().input(|i| i.time) * 2.4).sin() as f32 * 0.5 + 0.5
                    } else {
                        0.0
                    };
                    chip(ui, txt, color, pulse);
                    ui.label(
                        RichText::new(format!("height {}", s.tip.height))
                            .strong()
                            .color(TEXT)
                            .size(13.0),
                    );
                    ui.label(RichText::new(format_time(s.tip.header.time) + " UTC").color(MUTED));
                    ui.separator();
                    let connected = self
                        .status
                        .peers
                        .iter()
                        .filter(|p| p.state.connected())
                        .count();
                    if connected > 0 {
                        chip(ui, &format!("{} node(s)", connected), SKY, 0.0);
                        ui.label(RichText::new("see Peers tab").color(MUTED));
                    } else if let Some(p) = self.status.peer {
                        ui.label(format!("peer {} {}", p, self.status.peer_agent));
                    } else {
                        ui.label(RichText::new(&s.path).weak());
                    }
                });
                if self.running() && self.status.peer_height > 0 {
                    let target = self.status.peer_height.max(s.tip.height);
                    let frac = s.tip.height as f32 / target as f32;
                    // Smooth the bar toward the real value instead of jumping.
                    let shown = ui.ctx().animate_value_with_time(
                        egui::Id::unique("sync-progress"),
                        frac,
                        0.45,
                    );
                    // Black text on the orange bar.
                    ui.add(
                        egui::ProgressBar::new(shown).fill(ACCENT).text(
                            RichText::new(format!(
                                "{} / {} ({:.1}%)",
                                s.tip.height,
                                target,
                                frac * 100.0
                            ))
                            .color(INK),
                        ),
                    );
                }
            }
            ui.add_space(4.0);
        });
    }

    fn log_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(110.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Log");
                    if ui.small_button("Clear").clicked() {
                        lock(&self.logs).clear();
                    }
                });
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in lock(&self.logs).iter() {
                            ui.label(
                                RichText::new(line)
                                    .monospace()
                                    .size(11.0)
                                    .color(log_color(line)),
                            );
                        }
                    });
            });
    }

    fn recent_panel(&mut self, ui: &mut egui::Ui, s: &Snapshot) {
        egui::Panel::left("recent")
            .resizable(true)
            .default_size(310.0)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.strong(format!("Latest {} headers", s.recent.len()));
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new("recent_grid")
                            .striped(true)
                            .num_columns(3)
                            .show(ui, |ui| {
                                for info in &s.recent {
                                    let sel = s
                                        .selected
                                        .as_ref()
                                        .is_some_and(|x| x.height == info.height);
                                    // Black text when the orange selection is behind it.
                                    let height_text = RichText::new(info.height.to_string())
                                        .color(if sel { INK } else { TEXT });
                                    if ui.selectable_label(sel, height_text).clicked() {
                                        self.select(info.height);
                                    }
                                    ui.label(
                                        RichText::new(format_time(info.header.time)).size(11.0),
                                    );
                                    let h = info.hash.to_string();
                                    ui.label(
                                        RichText::new(format!("{}…{}", &h[..8], &h[56..]))
                                            .monospace()
                                            .size(11.0),
                                    )
                                    .on_hover_text(h);
                                    ui.end_row();
                                }
                            });
                    });
            });
    }

    fn explorer(&mut self, ui: &mut egui::Ui, s: &Snapshot) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            // Segmented tabs: the active one is filled with the accent colour.
            let tab_button = |ui: &mut egui::Ui, tab: Tab, label: String, current: Tab| {
                let selected = current == tab;
                let text = RichText::new(label)
                    .strong()
                    .color(if selected { INK } else { MUTED });
                let clicked = ui
                    .add(egui::Button::selectable(selected, text).corner_radius(7.0))
                    .clicked();
                clicked.then_some(tab)
            };
            let connected = self
                .status
                .peers
                .iter()
                .filter(|p| p.state.connected())
                .count();
            let mut chosen = None;
            for (tab, label) in [
                (Tab::Header, "Header".to_string()),
                (Tab::TxOutProof, "TxOutProof".to_string()),
                (Tab::Charts, "Charts".to_string()),
                (Tab::Peers, format!("Peers ({})", connected)),
            ] {
                if let Some(t) = tab_button(ui, tab, label, self.tab) {
                    chosen = Some(t);
                }
            }
            if let Some(t) = chosen {
                self.tab = t;
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("height, block hash, or \"tip\"")
                    .desired_width((ui.available_width() - 180.0).clamp(160.0, 520.0))
                    .font(egui::TextStyle::Monospace),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Find").clicked() || enter {
                self.run_query();
            }
            ui.checkbox(&mut self.follow_tip, "Follow tip");
        });
        if let Some(e) = &self.query_error {
            ui.colored_label(Color32::from_rgb(220, 60, 60), e);
        }
        ui.add_space(6.0);
        match self.tab {
            Tab::Header => {
                let scroll = match self.screenshot_scroll {
                    Some(px) => egui::ScrollArea::vertical().vertical_scroll_offset(px),
                    None => egui::ScrollArea::vertical(),
                };
                scroll
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.header_tab(ui, s));
            }
            Tab::TxOutProof => {
                let scroll = match self.screenshot_scroll {
                    Some(px) => egui::ScrollArea::vertical().vertical_scroll_offset(px),
                    None => egui::ScrollArea::vertical(),
                };
                scroll
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.txproof_tab(ui, s));
            }
            Tab::Charts => self.charts_tab(ui, s),
            Tab::Peers => self.peers_tab(ui),
        }
    }

    fn run_txproof(&mut self) {
        let parsed = bithead::txoutproof::decode_hex(&self.txproof_input)
            .and_then(|raw| bithead::txoutproof::parse_input(&raw).map(|input| (raw, input)));
        match parsed {
            Ok((raw, input)) => {
                let (header, proof) = match input {
                    bithead::txoutproof::ProofInput::TxOutProof(proof) => (None, proof),
                    bithead::txoutproof::ProofInput::MerkleBlock(mb) => (Some(mb.header), mb.proof),
                };
                let extraction = bithead::txoutproof::extract(&proof);
                let block = extraction.as_ref().ok().and_then(|ex| {
                    self.chain()
                        .and_then(|c| bithead::txoutproof::find_by_merkle_root(&lock(c), &ex.root))
                });
                self.txproof_view = Some(TxProofView {
                    raw,
                    header,
                    proof,
                    extraction,
                    block,
                });
                self.txproof_error = None;
            }
            Err(e) => {
                self.txproof_view = None;
                self.txproof_error = Some(e.to_string());
            }
        }
    }

    /// Fill the input with a proof for this network's genesis block
    /// (a single coinbase transaction, so its id is the Merkle root).
    fn fill_genesis_txproof(&mut self) {
        let hex = self.chain().and_then(|chain| {
            let c = lock(chain);
            c.get(0).map(|g| {
                // u32 transaction count (1), hash count (1), the coinbase
                // id, then one flag byte with its single bit set.
                let mut bytes = vec![1u8, 0u8, 0u8, 0u8, 1u8];
                bytes.extend_from_slice(&g.header.merkle_root.0);
                bytes.extend([1u8, 1u8]);
                bytes
                    .iter()
                    .map(|b| format!("{:02x}", b))
                    .collect::<String>()
            })
        });
        if let Some(hex) = hex {
            self.txproof_input = hex;
        }
        self.run_txproof();
    }

    fn txproof_tab(&mut self, ui: &mut egui::Ui, s: &Snapshot) {
        ui.label(
            RichText::new(
                "A txoutproof (Bitcoin Core: gettxoutproof) proves that some transactions are \
                 in a block, without sending the whole block. The prover sends the block's \
                 transaction count, the Merkle hashes needed to rebuild its root, and flag \
                 bits marking the path down to the matched transactions. Paste a proof as \
                 hex below (a txoutproof from gettxoutproof, or a full merkleblock with its \
                 header): it is split into its fields in colour, the partial tree \
                 is rebuilt node by node, and the result is checked against the current \
                 chain headers.",
            )
            .color(MUTED),
        );
        ui.add_space(4.0);
        // Pasting must work even if the field was never clicked: egui
        // delivers clipboard text only to the focused widget, so when
        // nothing has focus we take the paste event ourselves. When a
        // field has focus, egui pastes into that field as usual.
        if ui.ctx().memory(|m| m.focused()).is_none() {
            let pasted = ui.ctx().input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::Paste(text) => Some(text.clone()),
                        _ => None,
                    })
                    .next_back()
            });
            if let Some(text) = pasted {
                self.txproof_input = text;
            }
        }
        let input_resp = ui.add(
            egui::TextEdit::multiline(&mut self.txproof_input)
                .hint_text("Click here and press Ctrl+V to paste a txoutproof hex …")
                .desired_rows(3)
                .desired_width(ui.available_width())
                .font(egui::TextStyle::Monospace),
        );
        ui.horizontal(|ui| {
            if ui
                .add(
                    egui::Button::new(RichText::new("Parse and validate").strong().color(INK))
                        .fill(ACCENT),
                )
                .clicked()
            {
                self.run_txproof();
            }
            if ui.button("Paste").clicked() {
                // Focus the field; the next Ctrl+V then lands in it.
                input_resp.request_focus();
            }
            if ui.button("Fill genesis example").clicked() {
                self.fill_genesis_txproof();
            }
            if ui.button("Clear").clicked() {
                self.txproof_input.clear();
                self.txproof_view = None;
                self.txproof_error = None;
            }
        });
        if let Some(e) = &self.txproof_error {
            ui.colored_label(RED, e);
        }
        let Some(view) = &self.txproof_view else {
            ui.label(
                RichText::new("No proof parsed yet. Use the genesis example to see how it works.")
                    .color(MUTED),
            );
            return;
        };
        ui.add_space(6.0);
        if let Some(hdr) = &view.header {
            ui.label(RichText::new("Block header (from merkleblock)").strong());
            let header_hex: String = view.raw[..80]
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect();
            ui.label(RichText::new(header_hex).monospace().color(MUTED));
            ui.label(RichText::new(format!("Block hash:  {}", hdr.hash())).monospace());
            ui.label(
                RichText::new(format!(
                    "Merkle root: {} · {} UTC · bits 0x{:08x} · nonce {}",
                    hdr.merkle_root,
                    format_time(hdr.time),
                    hdr.bits,
                    hdr.nonce
                ))
                .color(MUTED),
            );
            ui.add_space(4.0);
        }
        ui.label(RichText::new("Wire format, split by field").strong());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Transaction count").strong().color(SKY));
            ui.label(RichText::new("Hashes").strong().color(AMBER));
            ui.label(RichText::new("Flag bits").strong().color(VIOLET));
        });
        ui.horizontal_wrapped(|ui| {
            for (range, color) in [
                (&view.proof.spans.0, SKY),
                (&view.proof.spans.1, AMBER),
                (&view.proof.spans.2, VIOLET),
            ] {
                let hex: String = view.raw[range.clone()]
                    .iter()
                    .map(|b| format!("{:02x}", b))
                    .collect();
                ui.label(RichText::new(hex).monospace().color(color));
            }
        });
        ui.add_space(4.0);
        let bits_total = view.proof.bits.len() * 8;
        let bits_used = view
            .extraction
            .as_ref()
            .map(|ex| ex.bits_used)
            .unwrap_or(bits_total);
        let bit_chars: Vec<char> = (0..bits_used)
            .map(|i| {
                if (view.proof.bits[i / 8] >> (i % 8)) & 1 == 1 {
                    '1'
                } else {
                    '0'
                }
            })
            .collect();
        let bit_string = bit_chars
            .chunks(8)
            .map(|c| c.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");
        // Fixed label gutter, explanation takes the rest of the width.
        let label_w = 210.0;
        let value_w = (ui.available_width() - label_w - 24.0).max(140.0);
        let field =
            |ui: &mut egui::Ui, name: String, color: Color32, add: &dyn Fn(&mut egui::Ui)| {
                ui.horizontal(|ui| {
                    ui.scope(|ui| {
                        ui.set_min_width(label_w);
                        ui.set_max_width(label_w);
                        ui.label(RichText::new(name).strong().color(color));
                    });
                    ui.scope(|ui| {
                        ui.set_min_width(value_w);
                        ui.set_max_width(value_w);
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            add(ui);
                        });
                    });
                });
                ui.separator();
            };
        field(ui, "1 · Transaction count".to_string(), SKY, &|ui| {
            ui.label(
                RichText::new(view.proof.tx_count.to_string())
                    .strong()
                    .color(SKY),
            );
            ui.label(
                RichText::new(
                    "Total transactions in the block. The full Merkle tree is built \
                             over this many leaves, even though only a few are proven here.",
                )
                .color(MUTED),
            );
        });
        field(
            ui,
            format!("2 · Hashes ({})", view.proof.hashes.len()),
            AMBER,
            &|ui| {
                for (i, h) in view.proof.hashes.iter().enumerate() {
                    ui.label(
                        RichText::new(format!("#{}  {}", i, h))
                            .monospace()
                            .color(AMBER),
                    );
                }
                ui.label(
                    RichText::new(
                        "Merkle nodes supplied by the prover. Rebuilding the tree consumes \
                             them in the order the flag bits demand.",
                    )
                    .color(MUTED),
                );
            },
        );
        field(ui, "3 · Flag bits".to_string(), VIOLET, &|ui| {
            ui.label(
                RichText::new(if bit_string.is_empty() {
                    "(none)".to_string()
                } else {
                    bit_string.clone()
                })
                .monospace()
                .color(VIOLET),
            );
            ui.label(
                RichText::new(format!(
                    "One bit per visited node, in preorder ({} of {} bits used). \
                             1 = this subtree contains a matched transaction, expand it; \
                             0 = no match here, take the next supplied hash instead.",
                    bits_used, bits_total
                ))
                .color(MUTED),
            );
        });
        ui.add_space(8.0);
        match &view.extraction {
            Err(e) => {
                ui.label(
                    RichText::new(format!("Invalid proof: {}", e))
                        .color(RED)
                        .strong(),
                );
                ui.label(
                    RichText::new(
                        "The wire fields above were readable, but the partial Merkle tree \
                         could not be rebuilt from them, so nothing is proven.",
                    )
                    .color(MUTED),
                );
            }
            Ok(ex) => {
                ui.label(RichText::new("Rebuilt partial Merkle tree").strong());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Matched tx").strong().color(GREEN));
                    ui.label(RichText::new("Supplied hash").strong().color(AMBER));
                    ui.label(RichText::new("Internal node").strong().color(SKY));
                });
                for node in &ex.nodes {
                    let (color, kind) = match node.kind {
                        NodeKind::MatchedTx => (GREEN, "tx"),
                        NodeKind::SuppliedHash => (AMBER, "hash"),
                        NodeKind::Internal => (SKY, "node"),
                    };
                    let indent = "  ".repeat((ex.tree_height - node.height) as usize);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("{}{}", indent, kind))
                                .strong()
                                .color(color),
                        );
                        ui.label(RichText::new(node.hash.to_string()).monospace());
                        ui.label(
                            RichText::new(format!(
                                "(height {}, index {}, flag {})",
                                node.height,
                                node.index,
                                if node.flag { 1 } else { 0 }
                            ))
                            .color(MUTED),
                        );
                    });
                }
                ui.add_space(8.0);
                ui.label(RichText::new("Validation calculation").strong());
                ui.label(
                    RichText::new(
                        "Each internal node is recomputed as sha256d(left || right), children \
                         first. Hover a short hash to see it in full. The last result is the \
                         Merkle root that the verdict below compares with the header.",
                    )
                    .color(MUTED),
                );
                if ex.steps.is_empty() {
                    ui.label(
                        RichText::new(
                            "No internal nodes: a single-transaction block, so the supplied \
                             hash is itself the Merkle root.",
                        )
                        .color(MUTED),
                    );
                }
                for (i, step) in ex.steps.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{}. node (height {}, index {}):",
                                i + 1,
                                step.height,
                                step.index
                            ))
                            .strong()
                            .color(SKY),
                        );
                        ui.label(RichText::new("sha256d(").color(MUTED));
                        ui.label(
                            RichText::new(short_hash(&step.left))
                                .monospace()
                                .color(AMBER),
                        )
                        .on_hover_text(step.left.to_string());
                        ui.label(RichText::new("||").color(MUTED));
                        ui.label(
                            RichText::new(short_hash(&step.right))
                                .monospace()
                                .color(AMBER),
                        )
                        .on_hover_text(step.right.to_string());
                        ui.label(RichText::new(") =").color(MUTED));
                        ui.label(
                            RichText::new(short_hash(&step.result))
                                .monospace()
                                .strong()
                                .color(SKY),
                        )
                        .on_hover_text(step.result.to_string());
                    });
                    if step.right_duplicated {
                        ui.label(
                            RichText::new(
                                "right child missing (odd transaction count): left hash duplicated",
                            )
                            .color(MUTED),
                        );
                    }
                }
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Computed root:").strong().color(SKY));
                    ui.label(RichText::new(short_hash(&ex.root)).monospace().color(SKY))
                        .on_hover_text(ex.root.to_string());
                });
                if let Some(hdr) = &view.header {
                    let equal = ex.root == hdr.merkle_root;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Header root (merkleblock):").color(MUTED));
                        ui.label(
                            RichText::new(short_hash(&hdr.merkle_root))
                                .monospace()
                                .color(MUTED),
                        )
                        .on_hover_text(hdr.merkle_root.to_string());
                        ui.label(
                            RichText::new(if equal { "equal" } else { "different" })
                                .strong()
                                .color(if equal { GREEN } else { RED }),
                        );
                    });
                }
                if let Some(b) = &view.block {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Chain block at height {} root:", b.height))
                                .color(MUTED),
                        );
                        ui.label(
                            RichText::new(short_hash(&b.header.merkle_root))
                                .monospace()
                                .color(MUTED),
                        )
                        .on_hover_text(b.header.merkle_root.to_string());
                        ui.label(RichText::new("equal").strong().color(GREEN));
                    });
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "Transactions proven included ({})",
                        ex.matched.len()
                    ))
                    .strong()
                    .color(GREEN),
                );
                if ex.matched.is_empty() {
                    ui.label(
                        RichText::new("None. The flags matched no transaction in this proof.")
                            .color(MUTED),
                    );
                }
                for txid in &ex.matched {
                    ui.label(RichText::new(txid.to_string()).monospace().color(GREEN));
                }
                ui.add_space(6.0);
                let header_mismatch = view
                    .header
                    .as_ref()
                    .is_some_and(|h| h.merkle_root != ex.root);
                match &view.block {
                    _ if header_mismatch => {
                        ui.label(
                            RichText::new("NOT valid: proof does not match its header")
                                .strong()
                                .color(RED),
                        );
                        ui.label(format!(
                            "The recomputed root {} does not equal the Merkle root {} of the \
                             header included in this merkleblock.",
                            ex.root,
                            view.header.as_ref().unwrap().merkle_root
                        ));
                    }
                    Some(b) => {
                        ui.label(
                            RichText::new("VALID on the current chain")
                                .strong()
                                .color(GREEN),
                        );
                        ui.label(format!(
                            "The recomputed Merkle root {} equals the header Merkle root of \
                             block {} at height {} ({} confirmation(s), {} UTC). The matched \
                             transactions above are therefore included in that block, on the \
                             {} chain you are synced to.",
                            ex.root,
                            b.hash,
                            b.height,
                            s.tip.height - b.height + 1,
                            format_time(b.header.time),
                            self.network.name()
                        ));
                    }
                    None => {
                        ui.label(
                            RichText::new("NOT valid on the current chain")
                                .strong()
                                .color(RED),
                        );
                        ui.label(format!(
                            "The tree rebuilt fine, giving Merkle root {}, but no header in \
                             the current {} chain has that root. The proof is for another \
                             network, or for a block this chain has not synced yet.",
                            ex.root,
                            self.network.name()
                        ));
                    }
                }
                ui.label(
                    RichText::new(format!(
                        "Hashes used {}/{} · flag bits used {}/{} · tree height {} over {} \
                         transaction(s) · recomputed root {}",
                        ex.hashes_used,
                        view.proof.hashes.len(),
                        ex.bits_used,
                        bits_total,
                        ex.tree_height,
                        view.proof.tx_count,
                        ex.root
                    ))
                    .color(MUTED),
                );
            }
        }
    }

    fn peers_tab(&mut self, ui: &mut egui::Ui) {
        let mut peers = self.status.peers.clone();
        // Connected nodes first, then by address.
        peers.sort_by(|a, b| {
            (!a.state.connected())
                .cmp(&(!b.state.connected()))
                .then_with(|| a.addr.to_string().cmp(&b.addr.to_string()))
        });
        let connected = peers.iter().filter(|p| p.state.connected()).count();
        ui.label(format!(
            "{} node(s) connected · {} tracked this run · our height {}",
            connected,
            peers.len(),
            self.status.peer_height
        ));
        ui.add_space(6.0);
        if peers.is_empty() {
            ui.label("No nodes yet. Peers appear here as soon as sync connects to them.");
            return;
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Proportional columns over the full page width: wide
                // fields (node, client, error) get more room than short
                // numeric ones, and the table never exceeds the page.
                let fractions = [0.17, 0.10, 0.17, 0.08, 0.09, 0.08, 0.09, 0.09, 0.13];
                let avail = ui.available_width() - 12.0 * (fractions.len() - 1) as f32;
                let col_w = |i: usize| (avail * fractions[i]).max(44.0);
                let cell = |ui: &mut egui::Ui, i: usize, add: &dyn Fn(&mut egui::Ui)| {
                    ui.scope(|ui| {
                        ui.set_min_width(col_w(i));
                        ui.set_max_width(col_w(i));
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            add(ui);
                        });
                    });
                };
                egui::Frame::new()
                    .fill(RAISED)
                    .inner_margin(egui::Margin::symmetric(6, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (i, h) in [
                                "Node",
                                "Status",
                                "Client",
                                "Protocol",
                                "Height",
                                "Headers",
                                "Connected",
                                "Last seen",
                                "Error",
                            ]
                            .iter()
                            .enumerate()
                            {
                                cell(ui, i, &|ui| {
                                    ui.label(RichText::new(*h).strong().size(12.5).color(TEXT));
                                });
                            }
                        });
                    });
                let mut stripe = false;
                for p in &peers {
                    stripe = !stripe;
                    let fill = if stripe {
                        Color32::from_rgb(21, 29, 38)
                    } else {
                        Color32::TRANSPARENT
                    };
                    egui::Frame::new()
                        .fill(fill)
                        .inner_margin(egui::Margin::symmetric(6, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let mono = |t: String| RichText::new(t).monospace().size(11.0);
                                cell(ui, 0, &|ui| {
                                    ui.label(mono(p.addr.to_string()));
                                });
                                cell(ui, 1, &|ui| {
                                    let color = match p.state {
                                        PeerState::Connecting => AMBER,
                                        PeerState::Syncing => SKY,
                                        PeerState::Synced => GREEN,
                                        PeerState::Disconnected => MUTED,
                                        PeerState::Fork => RED,
                                    };
                                    ui.label(RichText::new(p.state.label()).color(color));
                                });
                                cell(ui, 2, &|ui| {
                                    let client = if p.user_agent.is_empty() {
                                        "—".to_string()
                                    } else {
                                        p.user_agent.clone()
                                    };
                                    ui.label(mono(client))
                                        .on_hover_text(format!("services {}", p.services));
                                });
                                cell(ui, 3, &|ui| {
                                    ui.label(if p.version == 0 {
                                        "—".to_string()
                                    } else {
                                        p.version.to_string()
                                    });
                                });
                                cell(ui, 4, &|ui| {
                                    let best = p.best_height.max(p.start_height);
                                    ui.label(if best == 0 {
                                        "—".to_string()
                                    } else {
                                        best.to_string()
                                    });
                                });
                                cell(ui, 5, &|ui| {
                                    ui.label(p.headers_received.to_string());
                                });
                                cell(ui, 6, &|ui| {
                                    ui.label(fmt_age(p.connected_at.elapsed().as_secs()));
                                });
                                cell(ui, 7, &|ui| {
                                    ui.label(format!(
                                        "{} ago",
                                        fmt_age(p.last_seen.elapsed().as_secs())
                                    ));
                                });
                                cell(ui, 8, &|ui| {
                                    if p.error.is_empty() {
                                        ui.label("—");
                                    } else {
                                        ui.label(
                                            RichText::new(&p.error)
                                                .color(Color32::from_rgb(220, 60, 60))
                                                .size(11.0),
                                        )
                                        .on_hover_text(&p.error);
                                    }
                                });
                            });
                        });
                }
            });
    }

    fn header_tab(&mut self, ui: &mut egui::Ui, s: &Snapshot) {
        if let Some(info) = &s.selected {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(info.height > 0, egui::Button::new("Prev"))
                    .clicked()
                {
                    self.select(info.height - 1);
                }
                if ui
                    .add_enabled(info.height < s.tip.height, egui::Button::new("Next"))
                    .clicked()
                {
                    self.select(info.height + 1);
                }
                ui.heading(format!("Block {}", info.height));
            });
            ui.add_space(4.0);
            self.details(ui, info, s);
        }
    }

    fn charts_tab(&mut self, ui: &mut egui::Ui, s: &Snapshot) {
        let Some(stats) = self.stats.clone() else {
            ui.label("Building charts…");
            return;
        };
        ui.label(
            "Estimated from the stored headers. Hashrate = work added over the window ÷ elapsed time \
             (≈ expected hashes per second). Retarget: difficulty change the network applied at each 2016-block period. \
             Grey vertical lines mark 1 January of each year.",
        );
        let mut reset = false;
        ui.horizontal(|ui| {
            reset = ui.button("Reset zoom").clicked();
            if ui.button("Export CSV").clicked() {
                let dir = PathBuf::from(&self.datadir).join(format!("{}-charts", self.network.name()));
                self.export_msg = Some(match export_charts(&stats, &dir) {
                    Ok(files) => {
                        sync::log(&format!("exported {} CSV file(s) to {}", files.len(), dir.display()));
                        Ok(format!("Exported {} CSV file(s) to {}", files.len(), dir.display()))
                    }
                    Err(e) => Err(format!("CSV export failed: {}", e)),
                });
            }
            ui.checkbox(&mut self.area_zoom, "Left-drag zooms into an area")
                .on_hover_text("On: left-drag draws a rectangle and zooms into it. Off: left-drag pans, right-drag zooms into an area.");
        });
        if let Some(msg) = &self.export_msg {
            match msg {
                Ok(m) => ui.colored_label(Color32::from_rgb(40, 170, 80), m),
                Err(m) => ui.colored_label(Color32::from_rgb(220, 60, 60), m),
            };
        }
        ui.label(if self.area_zoom {
            "Left-drag a rectangle on a chart to zoom into that area on the x-axis · the y-axis scales automatically to what is visible · double-click or Reset zoom to return · click the difficulty chart to open that block. Height charts share their x-axis."
        } else {
            "Left-drag to pan · right-drag a rectangle to zoom into that area on the x-axis · the y-axis scales automatically to what is visible · double-click or Reset zoom to return · click the difficulty chart to open that block. Height charts share their x-axis."
        });
        let area_zoom = self.area_zoom;
        // Charts fill the available space: full width, and a height that
        // grows with the window (about half the tab height per chart).
        // Reserve room for the vertical scrollbar inside the scroll area.
        let chart_width = (ui.available_width() - 18.0).max(200.0);
        let chart_height = (ui.available_height() * 0.5).clamp(200.0, 560.0);
        let mut open_height: Option<u32> = None;
        let charts_scroll = match self.screenshot_scroll {
            Some(px) => egui::ScrollArea::vertical().vertical_scroll_offset(px),
            None => egui::ScrollArea::vertical(),
        };
        charts_scroll.auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Difficulty");
                ui.checkbox(&mut self.chart_log, "log₁₀");
                ui.label("Click a point to open that block.");
            });
            let log = self.chart_log;
            let difficulty: Vec<[f64; 2]> = stats
                .difficulty
                .iter()
                .map(|p| [p[0], if log { p[1].log10() } else { p[1] }])
                .collect();
            let selected = s.selected.as_ref().map(|i| i.height as f64);
            let resp = chart_plot("difficulty", area_zoom, reset, chart_width, chart_height)
                .link_axis(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .link_cursor(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .x_axis_label("height")
                .label_formatter(move |pos| {
                    let (x, y) = hover_xy(pos);
                    let d = if log { 10f64.powf(y) } else { y };
                    Some(format!("height {:.0}\ndifficulty {}", x, fmt_difficulty(d)))
                })
                .show(ui, |plot| {
                    year_lines(plot, &stats);
                    fit_y_to_visible(plot, &[&difficulty], &[]);
                    plot.line(
                        Line::new("difficulty", PlotPoints::from(difficulty))
                            .color(ACCENT)
                            .width(2.0),
                    );
                    if let Some(x) = selected {
                        plot.vline(
                            egui_plot::VLine::new("selected", x)
                                .color(Color32::from_rgb(220, 120, 0)),
                        );
                    }
                    if plot.response().clicked() {
                        plot.pointer_coordinate()
                    } else {
                        None
                    }
                });
            if let Some(p) = resp.inner {
                open_height = Some(p.x.round().clamp(0.0, s.tip.height as f64) as u32);
            }

            ui.label("Average block interval (seconds, 144-block window)");
            chart_plot("interval", area_zoom, reset, chart_width, chart_height)
                .link_axis(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .link_cursor(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .x_axis_label("height")
                .label_formatter(|pos| {
                    let (x, y) = hover_xy(pos);
                    Some(format!("height {:.0}\n{:.0} s per block", x, y))
                })
                .show(ui, |plot| {
                    year_lines(plot, &stats);
                    fit_y_to_visible(plot, &[&stats.interval], &[TARGET_BLOCK_SECS]);
                    plot.line(
                        Line::new("interval", PlotPoints::from(stats.interval.clone())).color(SKY),
                    );
                    plot.hline(
                        egui_plot::HLine::new("target", TARGET_BLOCK_SECS)
                            .color(Color32::from_rgb(120, 120, 120)),
                    );
                });

            ui.horizontal(|ui| {
                ui.label("Estimated network hashrate, by window");
                for (_, name, color) in HASHRATE_WINDOWS {
                    ui.label(RichText::new("■").color(color));
                    ui.label(name);
                }
            });
            chart_plot("hashrate", area_zoom, reset, chart_width, chart_height)
                .link_axis(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .link_cursor(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .x_axis_label("height")
                .label_formatter(|pos| {
                    let (x, y) = hover_xy(pos);
                    Some(format!(
                        "height {:.0}\nhashrate {}",
                        x,
                        fmt_hashrate(10f64.powf(y))
                    ))
                })
                .show(ui, |plot| {
                    year_lines(plot, &stats);
                    let series: Vec<&[[f64; 2]]> =
                        stats.hashrate.iter().map(|s| s.as_slice()).collect();
                    fit_y_to_visible(plot, &series, &[]);
                    for (points, (_, name, color)) in stats.hashrate.iter().zip(HASHRATE_WINDOWS) {
                        plot.line(Line::new(name, PlotPoints::from(points.clone())).color(color));
                    }
                });

            ui.label("Difficulty change at each retarget (%)");
            chart_plot("retarget", area_zoom, reset, chart_width, chart_height)
                .link_axis(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .link_cursor(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .x_axis_label("height")
                .label_formatter(|pos| {
                    let (x, y) = hover_xy(pos);
                    Some(format!("height {:.0}\ndifficulty {:+.2} %", x, y))
                })
                .show(ui, |plot| {
                    year_lines(plot, &stats);
                    fit_y_to_visible(plot, &[&stats.retarget], &[0.0]);
                    plot.hline(
                        egui_plot::HLine::new("no change", 0.0)
                            .color(Color32::from_rgb(120, 120, 120)),
                    );
                    plot.line(
                        Line::new("retarget", PlotPoints::from(stats.retarget.clone()))
                            .color(Color32::from_rgb(45, 200, 190))
                            .style(egui_plot::LineStyle::Dotted { spacing: 4.0 }),
                    );
                });

            ui.label("Cumulative chainwork (log₂ of total work)");
            chart_plot("work", area_zoom, reset, chart_width, chart_height)
                .link_axis(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .link_cursor(
                    egui::Id::unique("height-charts"),
                    egui::Vec2b::new(true, false),
                )
                .x_axis_label("height")
                .label_formatter(|pos| {
                    let (x, y) = hover_xy(pos);
                    Some(format!("height {:.0}\nlog₂ work {:.2}", x, y))
                })
                .show(ui, |plot| {
                    year_lines(plot, &stats);
                    fit_y_to_visible(plot, &[&stats.cumulative_work], &[]);
                    plot.line(
                        Line::new(
                            "cumulative work",
                            PlotPoints::from(stats.cumulative_work.clone()),
                        )
                        .color(GREEN),
                    );
                });

            ui.label("Blocks per UTC day");
            chart_plot("per_day", area_zoom, reset, chart_width, chart_height)
                .x_axis_label("day")
                .label_formatter(|pos| {
                    let (x, y) = hover_xy(pos);
                    let date = format_time((x as u32).saturating_mul(86_400));
                    Some(format!("{}\n{:.0} blocks", &date[..10], y))
                })
                .show(ui, |plot| {
                    year_lines_by_day(plot, &stats);
                    fit_y_to_visible(plot, &[&stats.per_day], &[]);
                    plot.line(
                        Line::new("blocks per day", PlotPoints::from(stats.per_day.clone()))
                            .color(AMBER),
                    );
                });
        });
        if let Some(h) = open_height {
            self.select(h);
            self.tab = Tab::Header;
        }
    }

    fn details(&mut self, ui: &mut egui::Ui, info: &HeaderInfo, s: &Snapshot) {
        let h = &info.header;
        let mut goto = None;
        let mono = |t: String| RichText::new(t).monospace();
        // Fixed label gutter, value takes the rest of the page width,
        // with alternating row shading.
        let mut stripe = false;
        let mut row = |ui: &mut egui::Ui, name: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
            stripe = !stripe;
            let fill = if stripe {
                Color32::from_rgb(21, 29, 38)
            } else {
                Color32::TRANSPARENT
            };
            egui::Frame::new()
                .fill(fill)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.scope(|ui| {
                            ui.set_min_width(170.0);
                            ui.set_max_width(170.0);
                            ui.label(name);
                        });
                        add(ui);
                    });
                });
        };

        row(ui, "Hash", &mut |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(mono(info.hash.to_string()));
                if ui.small_button("Copy").clicked() {
                    ui.ctx().copy_text(info.hash.to_string());
                }
            });
        });

        row(ui, "Confirmations", &mut |ui| {
            ui.label((s.tip.height - info.height + 1).to_string());
        });

        row(ui, "Previous", &mut |ui| {
            if info.height > 0 {
                if ui.link(mono(h.prev_blockhash.to_string())).clicked() {
                    goto = Some(info.height - 1);
                }
            } else {
                ui.label("— (genesis)");
            }
        });

        row(ui, "Next", &mut |ui| match s.next {
            Some(n) if info.height < s.tip.height => {
                if ui.link(mono(n.to_string())).clicked() {
                    goto = Some(info.height + 1);
                }
            }
            _ => {
                ui.label("— (tip)");
            }
        });

        row(ui, "Merkle root", &mut |ui| {
            ui.label(mono(h.merkle_root.to_string()));
        });
        row(ui, "Time", &mut |ui| {
            ui.label(format!("{} UTC  ({})", format_time(h.time), h.time));
        });
        row(ui, "Version", &mut |ui| {
            let bip9 = if (h.version as u32) & 0xe000_0000 == 0x2000_0000 {
                // Bits 13-28 are general-purpose (BIP320 version rolling), not deployments.
                let bits: Vec<String> = (0..13)
                    .filter(|b| (h.version as u32) >> b & 1 == 1)
                    .map(|b| b.to_string())
                    .collect();
                if bits.is_empty() {
                    "  BIP9".to_string()
                } else {
                    format!("  BIP9, signalling bit {}", bits.join(", "))
                }
            } else {
                String::new()
            };
            ui.label(format!(
                "0x{:08x}  ({}){}",
                h.version as u32, h.version, bip9
            ));
        });
        row(ui, "Bits", &mut |ui| {
            ui.label(mono(format!("0x{:08x}", h.bits)));
        });
        row(ui, "Target", &mut |ui| {
            ui.label(mono(
                h.target().map(u256_hex).unwrap_or_else(|| "invalid".into()),
            ));
        });
        row(ui, "Difficulty", &mut |ui| {
            ui.label(fmt_difficulty(h.difficulty()));
        });
        row(ui, "Nonce", &mut |ui| {
            ui.label(format!("{}  (0x{:08x})", h.nonce, h.nonce));
        });
        row(ui, "Chain work", &mut |ui| {
            let work = u256_hex(info.chainwork);
            let work = work.trim_start_matches('0');
            ui.label(mono(format!(
                "0x{}  (2^{:.4})",
                work,
                info.chainwork.to_f64().log2()
            )));
        });

        row(ui, "Raw header", &mut |ui| {
            let raw: String = h.serialize().iter().map(|b| format!("{:02x}", b)).collect();
            ui.horizontal_wrapped(|ui| {
                // Show as much of the raw hex as fits on one line.
                let fit = ((ui.available_width() - 64.0) / 7.5).clamp(16.0, 160.0) as usize;
                if fit >= raw.len() {
                    ui.label(mono(raw.clone()).weak());
                } else {
                    ui.label(mono(format!("{}…", &raw[..fit])).weak())
                        .on_hover_text(&raw);
                }
                if ui
                    .small_button("Copy")
                    .on_hover_text("copy 80-byte header hex")
                    .clicked()
                {
                    ui.ctx().copy_text(raw.clone());
                }
            });
        });
        if let Some(g) = goto {
            self.select(g);
        }
    }
}

/// First 8 and last 4 hex characters of a hash, for compact display.
fn short_hash(h: &Hash256) -> String {
    let s = h.to_string();
    format!("{}…{}", &s[..8], &s[s.len() - 4..])
}

/// Write a PNG (RGBA8) with stored, uncompressed DEFLATE blocks.
fn write_png(path: &str, image: &egui::ColorImage) -> Result<(), String> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_data = Vec::with_capacity(4 + data.len());
        crc_data.extend_from_slice(kind);
        crc_data.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
    }
    let mut raw = Vec::with_capacity(image.height() * (1 + image.width() * 4));
    for y in 0..image.height() {
        raw.push(0); // filter: none
        for x in 0..image.width() {
            raw.extend_from_slice(&image[(x, y)].to_array());
        }
    }
    // zlib stream of stored blocks, with Adler-32 trailer.
    let mut zlib: Vec<u8> = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    if blocks.peek().is_none() {
        zlib.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        let last = blocks.peek().is_none();
        let len = block.len() as u16;
        zlib.push(u8::from(last));
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + byte as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(image.width() as u32).to_be_bytes());
    ihdr.extend_from_slice(&(image.height() as u32).to_be_bytes());
    ihdr.extend([8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png).map_err(|e| e.to_string())
}

fn u256_hex(v: U256) -> String {
    v.0.iter().rev().map(|l| format!("{:016x}", l)).collect()
}

fn fmt_difficulty(d: f64) -> String {
    const UNITS: [(f64, &str); 5] = [(1e15, "P"), (1e12, "T"), (1e9, "G"), (1e6, "M"), (1e3, "k")];
    for (scale, unit) in UNITS {
        if d >= scale {
            return format!("{:.3} {} ({:.0})", d / scale, unit, d);
        }
    }
    format!("{:.6}", d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_writer_signature_and_ihdr() {
        let image = egui::ColorImage::new([3, 2], vec![egui::Color32::from_rgb(10, 20, 30); 6]);
        let path =
            std::env::temp_dir().join(format!("bithead-test-png-{}.png", std::process::id()));
        write_png(path.to_str().unwrap(), &image).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(&bytes[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&bytes[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 3);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 2);
    }

    #[test]
    fn days_from_civil_matches_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2009, 1, 3) * 86_400, 1_230_940_800);
        assert_eq!(days_from_civil(2010, 1, 1) * 86_400, 1_262_304_000);
    }

    #[test]
    fn visible_y_range_only_fits_visible_points() {
        let series: [&[[f64; 2]]; 1] = [&[[0.0, 100.0], [5.0, 10.0], [9.0, 20.0], [50.0, 999.0]]];
        // Only x in 4..=10 counts: y 10..=20, padded by 8% of the span.
        let (min, max) = visible_y_range(&series, 4.0, 10.0, &[]).unwrap();
        assert!(
            (min - 9.2).abs() < 1e-9 && (max - 20.8).abs() < 1e-9,
            "{}..{}",
            min,
            max
        );
        // A reference line widens the fit.
        let (min, max) = visible_y_range(&series, 4.0, 10.0, &[0.0]).unwrap();
        assert!(
            (min + 1.6).abs() < 1e-9 && (max - 21.6).abs() < 1e-9,
            "{}..{}",
            min,
            max
        );
        // Nothing visible and no reference: no fit.
        assert_eq!(visible_y_range(&series, 100.0, 200.0, &[]), None);
        // A flat visible stretch still gets a usable range.
        assert_eq!(visible_y_range(&series, 5.0, 5.0, &[]), Some((9.0, 11.0)));
    }

    #[test]
    fn csv_export_writes_every_series() {
        let stats = Stats {
            difficulty: vec![[1.0, 1.0], [2.0, 4.5]],
            interval: vec![[2.0, 600.0]],
            hashrate: vec![vec![[2.0, 3.0]], vec![], vec![]],
            per_day: vec![[14_247.0, 144.0]],
            years: vec![(100, 2010, days_from_civil(2010, 1, 1) as f64)],
            ..Default::default()
        };
        let csvs = chart_csvs(&stats);
        assert_eq!(csvs.len(), 7);
        let difficulty = &csvs.iter().find(|(n, _)| *n == "difficulty.csv").unwrap().1;
        assert_eq!(difficulty, "height,difficulty\n1,1\n2,4.5\n");
        let hashrate = &csvs.iter().find(|(n, _)| *n == "hashrate.csv").unwrap().1;
        assert!(hashrate.contains("2,1000,,\n"), "{}", hashrate);
        let per_day = &csvs
            .iter()
            .find(|(n, _)| *n == "blocks_per_day.csv")
            .unwrap()
            .1;
        assert!(per_day.contains("2009-01-03,144\n"), "{}", per_day);

        let dir = std::env::temp_dir().join(format!("bithead-csv-{}", std::process::id()));
        let files = export_charts(&stats, &dir).unwrap();
        assert_eq!(files.len(), 7);
        assert!(dir.join("difficulty.csv").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
