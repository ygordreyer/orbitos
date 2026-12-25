use std::path::Path;
use std::time::Duration;

use common::constants::ALLIUM_SD_ROOT;
use common::game_info::GameInfo;
use common::locale::Locale;
use common::platform::{Key, KeyEvent, Platform};
use common::wifi::WiFiSettings;
use enum_map::EnumMap;
use tokio::process::Command;

fn enabled(config: &str) -> bool {
    let mut enabled = false;
    let mut configured = false;
    for line in config.lines() {
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let value = raw.trim().trim_matches('"').trim();
        match key.trim() {
            "cheevos_enable" => enabled = value == "true",
            "cheevos_username" => configured = !value.is_empty(),
            _ => {}
        }
    }
    enabled && configured
}

async fn connect(
    game: Option<&GameInfo>,
    load_wifi: impl FnOnce() -> Option<WiFiSettings>,
    config: &Path,
    start: impl FnOnce() -> anyhow::Result<()>,
    wait: impl Future<Output = ()>,
) -> Option<WiFiSettings> {
    // The launcher sets has_menu for both RetroArch launch modes.
    game.filter(|game| game.has_menu)?;
    let settings = load_wifi()?;
    if !settings.wifi
        || settings.ssid.trim().is_empty()
        || !std::fs::read_to_string(config).is_ok_and(|text| enabled(&text))
    {
        return None;
    }
    if start().is_err() {
        log::warn!("Could not start Wi-Fi for achievements");
        return None;
    }
    wait.await;
    Some(settings)
}

fn default_route(routes: &str) -> bool {
    routes.lines().any(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let ["wlan0", "00000000", _, flags, _, _, _, "00000000", ..] = fields.as_slice() else {
            return false;
        };
        // RTF_UP must be set and RTF_REJECT clear.
        u32::from_str_radix(flags, 16).is_ok_and(|flags| flags & 0x201 == 1)
    })
}

async fn ready() -> bool {
    common::wifi::interface_ip_address().ok().flatten().is_some()
        && std::fs::read_to_string("/proc/net/route").is_ok_and(|table| default_route(&table))
        && tokio::net::lookup_host(("retroachievements.org", 443))
            .await
            .is_ok_and(|mut addresses| addresses.any(|address| address.is_ipv4()))
}

async fn wait(
    mut probe: impl AsyncFnMut() -> bool,
    mut poll: impl AsyncFnMut() -> KeyEvent,
    keys: &mut EnumMap<Key, bool>,
) {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(12)) => {}
        _ = async {
            loop {
                match poll().await {
                    KeyEvent::Released(key) => keys[key] = false,
                    KeyEvent::Autorepeat(key) if keys[key] => continue,
                    KeyEvent::Pressed(_) | KeyEvent::Autorepeat(_) => break,
                }
            }
        } => {}
        _ = async {
            while !probe().await {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        } => {}
    }
}

pub async fn before_resume<P: Platform>(
    game: Option<&GameInfo>,
    locale: &Locale,
    platform: &mut P,
    keys: &mut EnumMap<Key, bool>,
) -> Option<WiFiSettings> {
    let wifi = || P::has_wifi().then(WiFiSettings::load).and_then(Result::ok);
    let config = ALLIUM_SD_ROOT.join("RetroArch/.retroarch/retroarch.cfg");
    connect(game, wifi, &config, common::wifi::wifi_on, async {
        // Drop a slow renderer on skip so it cannot draw over the game.
        let _message = Command::new("say")
            .arg(locale.t("connecting-achievements"))
            .kill_on_drop(true)
            .spawn();
        wait(ready, async || platform.poll().await, keys).await;
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use tokio::time::{Instant, sleep};

    const CONFIG: &str = "cheevos_enable = \"true\"\ncheevos_username = \"x\"\n";

    #[tokio::test]
    async fn resume_requires_all_settings() {
        let path = std::env::temp_dir().join(format!("resume-{}.cfg", std::process::id()));
        let game = GameInfo { has_menu: true, ..Default::default() };
        let settings = WiFiSettings { wifi: true, ssid: "test".into(), ..Default::default() };
        let skip = async |game: Option<&GameInfo>, settings: Option<WiFiSettings>| {
            assert!(connect(game, || settings, &path, || panic!("unexpected Wi-Fi startup"),
                async { panic!("unexpected wait") }).await.is_none());
        };
        skip(Some(&game), Some(settings.clone())).await;
        std::fs::write(&path, CONFIG).unwrap();
        skip(None, Some(settings.clone())).await;
        skip(Some(&GameInfo::default()), Some(settings.clone())).await;
        skip(Some(&game), None).await;
        skip(Some(&game), Some(WiFiSettings { wifi: false, ..settings.clone() })).await;
        skip(Some(&game), Some(WiFiSettings { ssid: String::new(), ..settings.clone() })).await;
        std::fs::write(&path, "cheevos_enable=false\ncheevos_username=x").unwrap();
        skip(Some(&game), Some(settings)).await;
        std::fs::remove_file(path).unwrap();
        assert!(!enabled("cheevos_enable = true"));
        assert!(!enabled("cheevos_username = x"));
        assert!(!enabled("cheevos_enable=true\ncheevos_username = \"  \""));
        assert!(!enabled("cheevos_enable=false\ncheevos_username=x"));
        assert!(!enabled("# cheevos_enable=true\ncheevos_username=x"));
        assert!(enabled("cheevos_enable=true\ncheevos_username=x"));
    }

    #[test]
    fn only_an_active_default_route_on_wifi_counts() {
        let route = "wlan0 00000000 0101A8C0 0003 0 0 0 00000000 0 0 0";
        assert!(default_route(route));
        assert!(!default_route(&route.replace("wlan0", "eth0")));
        assert!(!default_route(&route.replace("0003", "0002")));
        assert!(!default_route(&route.replace("0003", "0201")));
        assert!(!default_route(&route.replace("00000000 0 0 0", "00FFFFFF 0 0 0")));
    }

    #[tokio::test(start_paused = true)]
    async fn resume_starts_wifi_once_and_launches_as_soon_as_ready() {
        let config = std::env::temp_dir().join(format!("resume-flow-{}.cfg", std::process::id()));
        std::fs::write(&config, CONFIG).unwrap();
        let marker = config.with_extension("ready");
        let game = GameInfo {
            has_menu: true,
            command: "/bin/test".into(),
            args: vec!["-f".into(), marker.display().to_string()],
            ..Default::default()
        };
        let wifi = || Some(WiFiSettings { wifi: true, ssid: "test".into(), ..Default::default() });
        let start = Instant::now();
        let radio = std::cell::Cell::new(false);
        let start_radio = || {
            assert!(!radio.replace(true));
            Ok(())
        };
        let started = connect(Some(&game), wifi, &config, start_radio, async {
            assert!(radio.get());
            assert_eq!(
                Locale::new("en-US").t("connecting-achievements"),
                "Connecting for achievements..."
            );
            let mut probes = 0;
            let probe = async || {
                probes += 1;
                if probes == 3 {
                    std::fs::write(&marker, b"ready").unwrap();
                }
                marker.exists()
            };
            wait(probe, pending, &mut EnumMap::default()).await;
        })
        .await;
        assert!(started.is_some());
        assert_eq!(start.elapsed(), Duration::from_millis(500));
        assert!(game.command().status().unwrap().success());
        std::fs::remove_file(marker).unwrap();
        std::fs::remove_file(config).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_lookup_cannot_extend_deadline() {
        let start = Instant::now();
        wait(pending, pending, &mut EnumMap::default()).await;
        assert_eq!(start.elapsed(), Duration::from_secs(12));
    }

    #[tokio::test(start_paused = true)]
    async fn release_does_not_skip_but_press_interrupts_lookup() {
        let mut keys = EnumMap::default();
        keys[Key::Power] = true;
        let mut events = [
            KeyEvent::Autorepeat(Key::Power),
            KeyEvent::Released(Key::Power),
            KeyEvent::Pressed(Key::A),
        ].into_iter();
        let start = Instant::now();
        let poll = async || {
            sleep(Duration::from_millis(10)).await;
            events.next().unwrap()
        };
        wait(pending, poll, &mut keys).await;
        assert!(!keys[Key::Power]);
        assert_eq!(start.elapsed(), Duration::from_millis(30));
    }
}
