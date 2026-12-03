//! Majsoul hands-off mode (`majsoul.hands_off`): instead of playing the
//! bot's choices, switch on the client's own in-game toggles — 自動整理,
//! 自動和了, 鳴きなし and ツモ切り — and let the client play: every draw is
//! discarded, no call is made, and a win is taken when one comes.
//!
//! The toggles live in a panel opened and closed by a tab on its right. Pressing a toggle flips it, so each is pressed only when
//! its dot reads off on a screenshot: green is on, grey-blue is off. The
//! check runs at the start of every hand, so a toggle the client resets
//! between hands is switched back on. Like auto-rematch, a reading must
//! hold on two polls in a row, and again after the pause before a press.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chromiumoxide::page::Page;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use super::rematch::{coverage, reading_pause, region};
use crate::autoplay::cdp_input::{
    capture_viewport, dispatch_click, evaluate_canvas_rect, jittered_ms,
};
use crate::autoplay::context::{AutoplayContext, CanvasRect};
use crate::config::{AppConfig, Platform};
use crate::event_bus::MjaiBus;
use crate::schema::MjaiEvent;

/// A toggle row: where to press it and the area of its dot sampled for its
/// state (16:9-normalised, inset inside the dot).
struct Toggle {
    label: &'static str,
    centre: (f64, f64),
    dot: (f64, f64, f64, f64),
}

/// Rows measured from a live open panel (canvas 1760×985): each row is a
/// box from x 0.18 to 2.14 with its dot at x 0.5, ~0.17 across. Pressed
/// at the box's centre; the dot is sampled ±0.045 around its centre,
/// inside the solid green of an on dot (~0.15 across).
const fn row(label: &'static str, y: f64) -> Toggle {
    Toggle {
        label,
        centre: (1.16, y),
        dot: (0.455, y - 0.045, 0.545, y + 0.045),
    }
}

const TOGGLES: [Toggle; 4] = [
    row("自動整理", 3.96),
    row("自動和了", 5.04),
    row("鳴きなし", 6.13),
    row("ツモ切り", 7.21),
];

/// The ▶ tab at the foot of the closed panel's strip, and the area of it
/// sampled to tell that it is showing (canvas 1759×986).
const OPEN_TAB: (f64, f64) = (0.35, 6.67);
const OPEN_TAB_SAMPLE: (f64, f64, f64, f64) = (0.30, 6.59, 0.40, 6.75);

/// Share of a sample area that must match a colour.
const MIN_COVERAGE: f64 = 0.5;
/// The hand-start banner covers the table for a moment; reading under it
/// would only wait anyway.
const SETTLE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_secs(1);
const GIVE_UP_AFTER: Duration = Duration::from_secs(30);
/// Presses allowed per toggle, and on the tab, before giving up on a
/// client that ignores them.
const MAX_PRESSES: u32 = 3;

/// On: (57, 215, 68).
fn is_on_green([r, g, b]: [u8; 3]) -> bool {
    g > 160 && i16::from(g) - i16::from(r) > 100 && i16::from(g) - i16::from(b) > 100
}

/// Off: ~(52, 64, 105). The panel behind the dots is ~(4, 12, 42) to
/// (16, 20, 47).
fn is_off_grey([r, g, b]: [u8; 3]) -> bool {
    (35..=75).contains(&r) && (45..=85).contains(&g) && b > 85 && i16::from(b) - i16::from(r) > 35
}

/// The tab: (222, 146, 55).
fn is_tab_orange([r, g, b]: [u8; 3]) -> bool {
    r > 180 && (110..=180).contains(&g) && b < 100
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Panel {
    /// Each toggle's state, in [`TOGGLES`] order.
    Open([bool; 4]),
    Closed,
    /// Neither: a banner or animation in the way.
    Busy,
}

fn classify(dots: [(f64, f64); 4], tab: f64) -> Panel {
    let states = dots.map(|(on, off)| {
        if on >= MIN_COVERAGE {
            Some(true)
        } else if off >= MIN_COVERAGE {
            Some(false)
        } else {
            None
        }
    });
    if states.iter().all(Option::is_some) {
        return Panel::Open(states.map(|s| s == Some(true)));
    }
    if states.iter().all(Option::is_none) && tab >= MIN_COVERAGE {
        return Panel::Closed;
    }
    Panel::Busy
}

async fn enabled(cfg: &Arc<RwLock<AppConfig>>) -> bool {
    let guard = cfg.read().await;
    guard.autoplay.enabled
        && guard.autoplay.majsoul.hands_off
        && guard.platform.kind == Platform::Majsoul
}

/// Long-lived: one check per hand.
pub async fn sidebar_watcher(cfg: Arc<RwLock<AppConfig>>, ctx: Arc<AutoplayContext>, bus: MjaiBus) {
    let mut rx = bus.subscribe();
    loop {
        match rx.recv().await {
            Ok(MjaiEvent::StartKyoku { .. }) => {
                if enabled(&cfg).await {
                    switch_on(&cfg, &ctx).await;
                }
            }
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
    }
}

async fn switch_on(cfg: &Arc<RwLock<AppConfig>>, ctx: &AutoplayContext) {
    tokio::time::sleep(SETTLE).await;
    let started = Instant::now();
    let mut presses = [0u32; 4];
    let mut tab_presses = 0u32;
    let mut last: Option<Panel> = None;
    loop {
        if !enabled(cfg).await {
            return;
        }
        if started.elapsed() > GIVE_UP_AFTER {
            warn!(
                "hands-off: toggles not all on after {}s; giving up for this hand",
                GIVE_UP_AFTER.as_secs()
            );
            return;
        }
        let Some(page) = ctx.page.read().await.clone() else {
            tokio::time::sleep(POLL).await;
            continue;
        };
        let panel = match read_panel(&page).await {
            Ok((panel, _)) => panel,
            Err(e) => {
                debug!("hands-off: panel read failed: {e:#}");
                last = None;
                tokio::time::sleep(POLL).await;
                continue;
            }
        };
        if last.replace(panel) != Some(panel) {
            tokio::time::sleep(POLL).await;
            continue;
        }
        // `None` is the tab.
        let toggle = match panel {
            Panel::Open(states) => match states.iter().position(|on| !on) {
                None => {
                    debug!("hands-off: all toggles on");
                    return;
                }
                Some(i) if presses[i] < MAX_PRESSES => Some(i),
                Some(i) => {
                    warn!(
                        "hands-off: {} would not switch on; giving up for this hand",
                        TOGGLES[i].label
                    );
                    return;
                }
            },
            Panel::Closed if tab_presses < MAX_PRESSES => None,
            Panel::Closed => {
                warn!("hands-off: the toggle panel would not open; giving up for this hand");
                return;
            }
            Panel::Busy => {
                tokio::time::sleep(POLL).await;
                continue;
            }
        };

        let pause = reading_pause(&mut rand::rng());
        tokio::time::sleep(pause).await;
        let rect = match read_panel(&page).await {
            Ok((now, rect)) if now == panel => rect,
            _ => {
                last = None;
                continue;
            }
        };
        let (target, label, count) = match toggle {
            Some(i) => (TOGGLES[i].centre, TOGGLES[i].label, &mut presses[i]),
            None => (OPEN_TAB, "the panel tab", &mut tab_presses),
        };
        *count += 1;
        match press(cfg, ctx, &page, &rect, target).await {
            Ok(()) => info!("hands-off: pressed {label}"),
            Err(e) => warn!("hands-off: pressing {label} failed: {e:#}"),
        }
        // The press should change the panel; what shows next has to prove
        // itself stable again.
        last = None;
        tokio::time::sleep(POLL).await;
    }
}

async fn press(
    cfg: &Arc<RwLock<AppConfig>>,
    ctx: &AutoplayContext,
    page: &Page,
    rect: &CanvasRect,
    target: (f64, f64),
) -> anyhow::Result<()> {
    let (hover, hold, jitter, glide) = {
        let guard = cfg.read().await;
        let m = &guard.autoplay.majsoul;
        (
            jittered_ms(m.hover_delay_ms, m.click_timing_jitter_ms),
            jittered_ms(m.click_hold_ms, m.click_timing_jitter_ms),
            m.click_jitter,
            m.cursor_glide,
        )
    };
    let (x, y) = rect.pixel_jittered(target.0, target.1, jitter, &mut rand::rng());
    let _input = ctx.input.lock().await;
    dispatch_click(page, x, y, hover, hold, glide).await
}

async fn read_panel(page: &Page) -> anyhow::Result<(Panel, CanvasRect)> {
    let rect = evaluate_canvas_rect(page).await?;
    let frame = capture_viewport(page).await?;
    let sample =
        |area, colour: fn([u8; 3]) -> bool| coverage(&region(&frame, &rect, area).concat(), colour);
    let dots = TOGGLES
        .each_ref()
        .map(|t| (sample(t.dot, is_on_green), sample(t.dot, is_off_grey)));
    Ok((classify(dots, sample(OPEN_TAB_SAMPLE, is_tab_orange)), rect))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Colours sampled from a live open panel: the dots, the ring round
    /// an on dot, the panel behind them, and the tab.
    #[test]
    fn colours_match_only_their_own_part() {
        let on = [57, 215, 68];
        let off = [[50, 62, 103], [53, 66, 106], [54, 66, 107]];
        let panel = [[4, 12, 42], [16, 20, 47], [25, 36, 69]];
        let tab = [222, 146, 55];
        assert!(is_on_green(on) && !is_off_grey(on) && !is_tab_orange(on));
        for p in off {
            assert!(
                is_off_grey(p) && !is_on_green(p) && !is_tab_orange(p),
                "{p:?}"
            );
        }
        for p in panel {
            assert!(
                !is_on_green(p) && !is_off_grey(p) && !is_tab_orange(p),
                "{p:?}"
            );
        }
        assert!(is_tab_orange(tab) && !is_on_green(tab) && !is_off_grey(tab));
    }

    #[test]
    fn panel_classifies_from_coverage() {
        const ON: (f64, f64) = (0.9, 0.0);
        const OFF: (f64, f64) = (0.0, 0.9);
        const NONE: (f64, f64) = (0.0, 0.0);
        assert_eq!(
            classify([ON, OFF, OFF, ON], 0.0),
            Panel::Open([true, false, false, true])
        );
        assert_eq!(classify([ON; 4], 0.9), Panel::Open([true; 4]));
        assert_eq!(classify([NONE; 4], 0.9), Panel::Closed);
        // Nothing showing at all is something in the way, not a closed panel.
        assert_eq!(classify([NONE; 4], 0.0), Panel::Busy);
        assert_eq!(classify([ON, NONE, OFF, OFF], 0.9), Panel::Busy);
    }
}
