//! The mod's page in Options > Mods: how far the far terrain reaches, how detailed it is near
//! you and in the distance, the vertex budget and the fog. A change is written into
//! `chunksmith-bridge/settings.txt` (`view=`, `detail=`, `distant=`, `budget=`, `fog=`), which
//! the far terrain reads every tick, so it shows at once. The page starts from that file, so an
//! edit by hand counts too.

use crate::far;
use mod_api::*;

/// The detail steps, coarse to fine: cell size near the player.
const DETAILS: [usize; 6] = [32, 16, 8, 4, 2, 1];
const DETAIL_NAMES: [&str; 6] = ["Lowest", "Very Low", "Low", "Medium", "High", "Ultra"];

/// Distant detail steps: where the land starts getting coarser, 256 << step blocks; step 2
/// (1024) is the default.
const DISTANT_STEPS: usize = 9;

fn distant_blocks(step: usize) -> f64 {
    far::DISTANT_MIN * f64::from(1u32 << step.min(DISTANT_STEPS - 1))
}

/// The slider position of a `distant=` (the nearest step).
fn distant_step(distant: f64) -> usize {
    ((distant / far::DISTANT_MIN).log2().round().max(0.0) as usize).min(DISTANT_STEPS - 1)
}

/// The slider position of a detail (the nearest step).
fn detail_index(detail: usize) -> usize {
    DETAILS.iter().enumerate().min_by_key(|(_, d)| d.abs_diff(detail)).map_or(1, |(i, _)| i)
}

const VIEW: &str = "view";
const DETAIL: &str = "detail";
const DISTANT: &str = "distant";
const BUDGET: &str = "budget";
const FOG: &str = "fog";
const VISITED: &str = "visited";
const FULL: &str = "full";
const ZOOM: &str = "zoom";
const FRONTIER: &str = "frontier";
/// Block-by-block ranges past the world's chunks.
const FULLS: [f64; 5] = [32.0, 64.0, 128.0, 256.0, 512.0];

/// Declares the settings, each starting from what `settings.txt` says now.
pub fn register(r: &mut dyn Registrar, look: far::Look, visited: bool, frontier: bool) {
    let zoom = if look.every { 3 } else { [1.0, 8.0, 32.0].iter().position(|&z| z == look.zoom_most).unwrap_or(1) };
    let specs = [
        SettingSpec::range(VIEW, "chunksmith_bridge.setting.view", 32.0, 1024.0, 32.0, f64::from(look.view / 16))
            .tooltip("chunksmith_bridge.setting.view.tooltip"),
        SettingSpec::choice(DETAIL, "chunksmith_bridge.setting.detail", DETAIL_NAMES.map(|n| format!("chunksmith_bridge.detail.{}", n.to_ascii_lowercase().replace(' ', "_"))), detail_index(look.detail))
            .tooltip("chunksmith_bridge.setting.detail.tooltip"),
        SettingSpec::choice(DISTANT, "chunksmith_bridge.setting.distant", (0..DISTANT_STEPS).map(|i| format!("chunksmith_bridge.distant.{i}")), distant_step(look.distant))
            .tooltip("chunksmith_bridge.setting.distant.tooltip"),
        SettingSpec::choice(FULL, "chunksmith_bridge.setting.full", (0..FULLS.len()).map(|i| format!("chunksmith_bridge.full.{i}")), FULLS.iter().position(|&f| f >= look.full).unwrap_or(0))
            .tooltip("chunksmith_bridge.setting.full.tooltip"),
        SettingSpec::range(BUDGET, "chunksmith_bridge.setting.budget", 2.0, 40.0, 1.0, look.budget as f64)
            .tooltip("chunksmith_bridge.setting.budget.tooltip"),
        SettingSpec::toggle(FOG, "chunksmith_bridge.setting.fog", look.fog).tooltip("chunksmith_bridge.setting.fog.tooltip"),
        SettingSpec::choice(ZOOM, "chunksmith_bridge.setting.zoom", (0..4).map(|i| format!("chunksmith_bridge.zoom.{i}")), zoom)
            .tooltip("chunksmith_bridge.setting.zoom.tooltip"),
        SettingSpec::toggle(VISITED, "chunksmith_bridge.setting.visited", visited).tooltip("chunksmith_bridge.setting.visited.tooltip"),
        SettingSpec::toggle(FRONTIER, "chunksmith_bridge.setting.frontier", frontier).tooltip("chunksmith_bridge.setting.frontier.tooltip"),
    ];
    for spec in specs {
        let _ = r.register_setting(spec);
    }
}

/// A setting changed on the page: the `settings.txt` line it stands for.
pub fn line(key: &str, value: SettingValue) -> Option<(&'static str, String)> {
    Some(match (key, value) {
        (VIEW, SettingValue::Range(v)) => ("view", ((v.round() as i32).clamp(32, 1024) * 16).to_string()),
        (DETAIL, SettingValue::Choice(i)) => ("detail", DETAILS[i.min(DETAILS.len() - 1)].to_string()),
        (DISTANT, SettingValue::Choice(i)) => ("distant", (distant_blocks(i) as i64).to_string()),
        (BUDGET, SettingValue::Range(v)) => ("budget", (v.round() as i64).clamp(2, 40).to_string()),
        (FULL, SettingValue::Choice(i)) => ("full", (FULLS[i.min(FULLS.len() - 1)] as i64).to_string()),
        (FOG, SettingValue::Toggle(on)) => ("fog", on.to_string()),
        (VISITED, SettingValue::Toggle(on)) => ("visited", on.to_string()),
        (FRONTIER, SettingValue::Toggle(on)) => ("frontier", on.to_string()),
        (ZOOM, SettingValue::Choice(i)) => ("zoom", i.min(3).to_string()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_map_to_the_nearest_step() {
        assert_eq!(detail_index(32), 0);
        assert_eq!(detail_index(8), 2);
        assert_eq!(detail_index(2), 4);
        assert_eq!(detail_index(1), 5);
        assert_eq!(detail_index(3), 3);
        assert_eq!(detail_index(64), 0);
    }

    #[test]
    fn distant_steps_round_trip() {
        for step in 0..DISTANT_STEPS {
            assert_eq!(distant_step(distant_blocks(step)), step);
        }
        assert_eq!(distant_blocks(2), far::DISTANT);
        assert_eq!(distant_blocks(DISTANT_STEPS - 1), far::DISTANT_MAX);
    }

    #[test]
    fn page_values_become_settings_lines() {
        assert_eq!(line(VIEW, SettingValue::Range(256.0)), Some(("view", "4096".into())));
        assert_eq!(line(DETAIL, SettingValue::Choice(5)), Some(("detail", "1".into())));
        assert_eq!(line(DISTANT, SettingValue::Choice(2)), Some(("distant", "1024".into())));
        assert_eq!(line(BUDGET, SettingValue::Range(12.0)), Some(("budget", "12".into())));
        assert_eq!(line(FOG, SettingValue::Toggle(false)), Some(("fog", "false".into())));
        assert_eq!(line("other", SettingValue::Toggle(false)), None);
    }
}
