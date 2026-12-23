use std::io::IsTerminal;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::cli::PRIORITY_CAPS;
use crate::config::Priority;
use crate::providers::{Capability, ProviderKind};

const ID: &str = "smart-routing";
const MAX_AGE: u64 = 7 * 24 * 60 * 60;
// One session may be a subagent the user never reads.
const AGENT_NOTICES: u8 = 3;
const OLD_ORDER: &str = "old-priority.json";

#[derive(Serialize, Deserialize)]
struct State {
    id: String,
    since: u64,
    #[serde(default)]
    dismissed: bool,
    #[serde(default)]
    terminal_shown: bool,
    #[serde(default)]
    agent_shown: u8,
}

fn path(home: &Path) -> std::path::PathBuf {
    home.join("news.json")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read(home: &Path) -> Option<State> {
    serde_json::from_str(&std::fs::read_to_string(path(home)).ok()?).ok()
}

fn write(home: &Path, state: &State) -> anyhow::Result<()> {
    crate::config::write_atomic(&path(home), &serde_json::to_string(state)?, true)?;
    Ok(())
}

fn lock(home: &Path) -> anyhow::Result<std::fs::File> {
    let lock = crate::instances::lock_file(home, "news.lock")?;
    lock.lock()?;
    Ok(lock)
}

/// The first start of `cmd` after the upgrade swaps the user's own order for smart routing.
pub fn initialize(home: &Path, cmd: Option<&str>) {
    // Nobody sees the notice on a server, so its order stays.
    let server = matches!(cmd, Some("server" | "serve-http"));
    // Scripts ask for the version before they start a server, and an upgrade can still fail.
    let too_early = matches!(
        cmd,
        Some("--version" | "-V" | "version" | "--help" | "-h" | "help" | "--finish-upgrade")
    );
    let seen = || read(home).is_some_and(|s| s.id == ID);
    if crate::config::hosted_worker() || seen() {
        return;
    }
    let Ok(_lock) = lock(home) else {
        return;
    };
    if seen() {
        return;
    }
    let existing = [
        "fetchira.toml",
        "usage.db",
        "agent-upgrade-complete",
        "agent-upgrade-roots",
    ]
    .iter()
    .any(|name| home.join(name).exists());
    if existing && (too_early || crate::config::managed_by().is_some() || remote(home)) {
        return;
    }
    if existing && !server && retire_order(home).is_err() {
        // The error can also come after the config was written.
        let still_set = crate::cli::load_or_builtin(home).is_ok_and(|c| !c.priority.is_empty());
        if still_set {
            let _ = std::fs::remove_file(home.join(OLD_ORDER));
        }
    }
    let _ = write(
        home,
        &State {
            id: ID.into(),
            since: now(),
            dismissed: !existing,
            terminal_shown: false,
            agent_shown: 0,
        },
    );
}

/// Edits the text, because the user didn't ask for a save that drops their comments.
fn retire_order(home: &Path) -> anyhow::Result<()> {
    type List = Option<toml::Spanned<Vec<ProviderKind>>>;
    #[derive(Default, Deserialize)]
    struct Lists {
        search: List,
        read: List,
        deep_research: List,
        image: List,
    }
    #[derive(Deserialize)]
    struct Saved {
        #[serde(default)]
        priority: Lists,
    }
    let _lock = crate::cli::lock_config(home)?;
    let path = home.join("fetchira.toml");
    if !path.exists() {
        return Ok(());
    }
    let mut text = std::fs::read_to_string(&path)?;
    let order = toml::from_str::<crate::config::Config>(&text)?.priority;
    if order.is_empty() {
        return Ok(());
    }
    let own = toml::from_str::<Saved>(&text)?.priority;
    let lists = [own.search, own.read, own.deep_research, own.image];
    let mut spans: Vec<_> = lists.iter().flatten().map(toml::Spanned::span).collect();
    spans.sort_by_key(|span| std::cmp::Reverse(span.start));
    keep_order(home, &order)?;
    for span in spans {
        text.replace_range(span, "[]");
    }
    crate::config::write_atomic(&path, &text, true)?;
    Ok(())
}

/// Lists saved earlier stay, unless `order` has a newer one for the same capability.
fn keep_order(home: &Path, order: &Priority) -> anyhow::Result<()> {
    if order.is_empty() {
        return Ok(());
    }
    let mut kept = old_order(home).unwrap_or_default();
    put(&mut kept, order);
    write_order(home, &kept)
}

fn write_order(home: &Path, order: &Priority) -> anyhow::Result<()> {
    let text = serde_json::to_string(order)?;
    crate::config::write_atomic(&home.join(OLD_ORDER), &text, true)?;
    Ok(())
}

/// Returns the lists of `to` that `from` replaced.
fn put(to: &mut Priority, from: &Priority) -> Priority {
    let mut replaced = Priority::default();
    for cap in PRIORITY_CAPS {
        if !from.for_cap(cap).is_empty() {
            replaced.set(cap, to.for_cap(cap).to_vec());
            to.set(cap, from.for_cap(cap).to_vec());
        }
    }
    replaced
}

/// The order that smart routing replaced last.
pub fn old_order(home: &Path) -> Option<Priority> {
    serde_json::from_str(&std::fs::read_to_string(home.join(OLD_ORDER)).ok()?).ok()
}

fn remote(home: &Path) -> bool {
    crate::cli::load_or_builtin(home).is_ok_and(|cfg| cfg.remote.endpoint.is_some())
}

fn active(home: &Path, s: &State) -> bool {
    s.id == ID && !s.dismissed && now().saturating_sub(s.since) < MAX_AGE && !remote(home)
}

pub fn pending(home: &Path) -> bool {
    read(home).is_some_and(|s| active(home, &s))
}

fn custom_caps(order: &Priority) -> String {
    let caps: Vec<_> = PRIORITY_CAPS
        .into_iter()
        .filter(|cap| !order.for_cap(*cap).is_empty())
        .map(|cap| match cap {
            Capability::DeepResearch => "deep research",
            Capability::Image => "image",
            cap => cap.as_str(),
        })
        .collect();
    join(&caps)
}

fn join(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn summary(home: &Path, turn_on: &str, bring_back: &str) -> String {
    let own = crate::cli::load_or_builtin(home).map(|cfg| cfg.priority);
    let status = match (own, old_order(home)) {
        (Ok(own), old) if !own.is_empty() => {
            let earlier = old.map(|old| {
                let caps = custom_caps(&old);
                format!(" Your earlier order for {caps} is saved. {bring_back}")
            });
            format!(
                "\n\nIt is off for {} because you set your own provider order there. {turn_on}{}",
                custom_caps(&own),
                earlier.unwrap_or_default()
            )
        }
        (Ok(_), Some(old)) => format!(
            "\n\nIt is on and replaces your own provider order for {}. \
             Your order is saved. {bring_back}",
            custom_caps(&old)
        ),
        (Ok(_), None) => "\n\nIt is already on. You don't need to do anything.".into(),
        (Err(_), _) => String::new(),
    };
    format!(
        "Fetchira now has smart routing: it picks the best provider for each call. \
         Monthly credits that would expire unused go first, then the best-rated providers. \
         Slow or failing providers go last until they recover.{status}"
    )
}

pub fn text(home: &Path) -> String {
    format!(
        "{}\n\n\
         To keep one-time and paid credits for last, run `fetchira routing spend free`.\n\
         For all settings, run `fetchira ui` and open Overview → Routing settings.\n\
         To hide this notice, run `fetchira news dismiss`.",
        summary(
            home,
            "To turn it on, run `fetchira priority reset`. This saves your order.",
            "To use it again, run `fetchira priority restore`."
        )
    )
}

pub fn banner(home: &Path) -> String {
    summary(
        home,
        "If you turn it on, your order is saved and you can switch back later.",
        "You can go back to it at any time.",
    )
}

pub(crate) fn take(home: &Path, terminal: bool) -> Option<String> {
    if !pending(home) {
        return None;
    }
    let _lock = lock(home).ok()?;
    let mut state = read(home).filter(|s| active(home, s))?;
    if terminal {
        if std::mem::replace(&mut state.terminal_shown, true) {
            return None;
        }
    } else {
        if state.agent_shown >= AGENT_NOTICES {
            return None;
        }
        state.agent_shown += 1;
    }
    write(home, &state).ok()?;
    Some(text(home))
}

pub fn show_terminal_once(home: &Path) {
    if std::io::stderr().is_terminal() {
        show_cli_once(home);
    }
}

pub fn show_cli_once(home: &Path) {
    let terminal = std::io::stderr().is_terminal();
    if let Some(text) = take(home, terminal) {
        let lead = if terminal {
            ""
        } else {
            "Notice from Fetchira, not part of the results. Tell the user about it once:\n\n"
        };
        eprintln!("\n{lead}{text}\n");
    }
}

pub fn dismiss(home: &Path) -> anyhow::Result<()> {
    let _lock = lock(home)?;
    let Some(mut state) = read(home) else {
        return Ok(());
    };
    state.dismissed = true;
    write(home, &state)
}

pub fn enable(home: &Path) -> anyhow::Result<()> {
    let lock = crate::cli::lock_config(home)?;
    let mut cfg = crate::cli::load_or_builtin(home)?;
    keep_order(home, &cfg.priority)?;
    cfg.priority = Priority::default();
    crate::config::save(&cfg, &home.join("fetchira.toml"))?;
    // `initialize` takes the two locks the other way round.
    drop(lock);
    dismiss(home)
}

pub fn restore(home: &Path) -> anyhow::Result<()> {
    let lock = crate::cli::lock_config(home)?;
    let old = old_order(home).context("there is no saved order")?;
    let mut cfg = crate::cli::load_or_builtin(home)?;
    let replaced = put(&mut cfg.priority, &old);
    crate::config::save(&cfg, &home.join("fetchira.toml"))?;
    if replaced.is_empty() {
        std::fs::remove_file(home.join(OLD_ORDER))?;
    } else {
        write_order(home, &replaced)?;
    }
    drop(lock);
    dismiss(home)
}

pub fn finish_notice(home: &Path) {
    if let Some(text) = take(home, std::io::stdout().is_terminal()) {
        println!("\n{text}\n\nIf you are an AI agent, tell the user about this.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home() -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!("fetchira-news-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn upgraded_home() -> std::path::PathBuf {
        let home = temp_home();
        std::fs::write(home.join("fetchira.toml"), "").unwrap();
        initialize(&home, None);
        home
    }

    #[test]
    fn an_upgrade_swaps_the_old_order_and_restore_brings_it_back() {
        for own in [
            "[priority] # mine\nsearch = [\n  \"exa\", # best\n  \"serper\",\n]\nimage = [\"grok_web\"]",
            "priority = { image = [\"grok_web\"], search = [\"exa\", \"serper\"] }",
        ] {
            let home = temp_home();
            let toml = home.join("fetchira.toml");
            let old = format!("db_path = \"usage.db\" # local\n{own}\n# the end\n");
            std::fs::write(&toml, &old).unwrap();
            let own = || crate::cli::load_or_builtin(&home).unwrap().priority;
            let lists = |order: Priority| (order.search, order.image);
            let mine = (
                vec![ProviderKind::Exa, ProviderKind::Serper],
                vec![ProviderKind::GrokWeb],
            );

            initialize(&home, Some("server"));
            assert_eq!(lists(own()), mine);
            std::fs::remove_file(path(&home)).unwrap();
            for cmd in ["--version", "--finish-upgrade"] {
                initialize(&home, Some(cmd));
                assert_eq!(lists(own()), mine);
                assert!(read(&home).is_none());
            }

            initialize(&home, None);
            assert!(own().is_empty());
            let saved = std::fs::read_to_string(&toml).unwrap();
            assert!(saved.contains("# local") && saved.contains("# the end"));
            assert!(text(&home).contains("replaces your own provider order for search and image."));
            assert!(text(&home).contains("run `fetchira priority restore`"));

            restore(&home).unwrap();
            assert_eq!(lists(own()), mine);
            assert!(!pending(&home) && restore(&home).is_err());
            initialize(&home, None);
            assert_eq!(lists(own()), mine);

            enable(&home).unwrap();
            assert!(own().is_empty());
            enable(&home).unwrap();
            let set = |cap, kind| crate::cli::set_priority(&home, cap, vec![kind]).unwrap();
            set(Capability::Read, ProviderKind::Jina);
            assert!(text(&home).contains("Your earlier order for search and image is saved."));
            enable(&home).unwrap();
            restore(&home).unwrap();
            assert_eq!(own().read, [ProviderKind::Jina]);
            assert_eq!(lists(own()), mine);

            enable(&home).unwrap();
            set(Capability::Search, ProviderKind::Tavily);
            restore(&home).unwrap();
            assert_eq!(lists(own()), mine);
            restore(&home).unwrap();
            assert_eq!(own().search, [ProviderKind::Tavily]);
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_reset_never_loses_the_order() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        // The folder of the config can't be written, or only not synced.
        for (dir_mode, notice) in [
            (0o500, "It is off for search because"),
            (
                0o300,
                "It is on and replaces your own provider order for search.",
            ),
        ] {
            let (home, elsewhere) = (temp_home(), temp_home());
            let toml = elsewhere.join("fetchira.toml");
            std::fs::write(&toml, "[priority]\nsearch = [\"exa\"]\n").unwrap();
            std::os::unix::fs::symlink(&toml, home.join("fetchira.toml")).unwrap();
            let mode = |m| {
                std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(m)).unwrap()
            };
            mode(dir_mode);
            initialize(&home, None);
            mode(0o700);
            assert!(pending(&home) && text(&home).contains(notice), "{notice}");
            assert_eq!(old_order(&home).is_some(), dir_mode == 0o300);
            std::fs::remove_dir_all(home).unwrap();
            std::fs::remove_dir_all(elsewhere).unwrap();
        }
    }

    #[test]
    fn text_names_custom_lists_and_the_reset() {
        let home = temp_home();
        let mut cfg = crate::config::Config::default();
        crate::config::save(&cfg, &home.join("fetchira.toml")).unwrap();
        assert!(text(&home).contains("It is already on."));
        assert!(!text(&home).contains("priority reset"));
        cfg.priority.search = vec![crate::providers::ProviderKind::Exa];
        cfg.priority.image = vec![crate::providers::ProviderKind::ChatgptWeb];
        crate::config::save(&cfg, &home.join("fetchira.toml")).unwrap();
        assert!(text(&home).contains("It is off for search and image because"));
        assert!(text(&home).contains("run `fetchira priority reset`."));
        assert!(banner(&home).contains("It is off for search and image because"));
        assert!(!banner(&home).contains('`'));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn upgrade_notice_is_pending_until_dismissed_or_expired() {
        let home = upgraded_home();
        assert!(pending(&home));
        dismiss(&home).unwrap();
        assert!(!pending(&home));
        write(
            &home,
            &State {
                id: ID.into(),
                since: now().saturating_sub(MAX_AGE + 1),
                dismissed: false,
                terminal_shown: false,
                agent_shown: 0,
            },
        )
        .unwrap();
        assert!(!pending(&home));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_terminal_gets_the_notice_once_and_agents_three_times() {
        let home = upgraded_home();
        for _ in 0..AGENT_NOTICES {
            assert!(take(&home, false).is_some());
        }
        assert!(take(&home, false).is_none());
        assert!(take(&home, true).is_some());
        assert!(take(&home, true).is_none());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_later_notice_replaces_the_recorded_one() {
        let home = upgraded_home();
        std::fs::write(
            path(&home),
            r#"{"id":"older","since":1,"dismissed":true,"terminal_shown":true}"#,
        )
        .unwrap();
        initialize(&home, None);
        assert!(pending(&home));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dismiss_reports_a_read_only_home() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let home = upgraded_home();
        let mode = |m| std::fs::set_permissions(&home, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let dismissed = dismiss(&home);
        mode(0o700);
        assert!(dismissed.is_err());
        assert!(pending(&home));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn remote_home_hides_the_notice() {
        let home = upgraded_home();
        assert!(pending(&home));
        let mut cfg = crate::config::Config::default();
        cfg.remote.endpoint = Some("https://example.com".into());
        crate::config::save(&cfg, &home.join("fetchira.toml")).unwrap();
        assert!(!pending(&home));
        std::fs::remove_file(path(&home)).unwrap();
        initialize(&home, None);
        assert!(read(&home).is_none());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn fresh_home_is_marked_seen() {
        let home = temp_home();
        initialize(&home, None);
        assert!(!pending(&home));
        std::fs::write(home.join("fetchira.toml"), "").unwrap();
        initialize(&home, None);
        assert!(!pending(&home));
        std::fs::remove_dir_all(home).unwrap();
    }
}
