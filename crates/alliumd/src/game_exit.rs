//! Hold MENU to leave the running game.

use std::time::{Duration, Instant};

/// How long MENU must be held alone before the game is asked to quit.
pub const EXIT_HOLD: Duration = Duration::from_millis(700);

/// Saving a state to the SD card takes seconds. A repeated request inside this window is ignored,
/// so an impatient second hold cannot interrupt the save.
const SAVE_GRACE: Duration = Duration::from_secs(15);

/// What a MENU press can still become. Any chord turns it into nothing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MenuGesture {
    #[default]
    Idle,
    /// Releasing opens the in-game menu; reaching `exit_at` first leaves the game.
    Alone { exit_at: Option<Instant> },
}

impl MenuGesture {
    pub fn press(unmodified: bool, can_exit: bool, now: Instant) -> Self {
        if unmodified {
            Self::Alone {
                exit_at: can_exit.then(|| now + EXIT_HOLD),
            }
        } else {
            Self::Idle
        }
    }

    pub fn cancel(&mut self) {
        *self = Self::Idle;
    }

    pub fn is_tap(self) -> bool {
        self != Self::Idle
    }

    pub fn exit_at(self) -> Option<Instant> {
        match self {
            Self::Idle => None,
            Self::Alone { exit_at } => exit_at,
        }
    }

    /// Consumes a completed hold, so the release that follows is not a tap.
    pub fn take_hold(&mut self, now: Instant) -> bool {
        let held = self.exit_at().is_some_and(|exit_at| now >= exit_at);
        if held {
            self.cancel();
        }
        held
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStep {
    /// Let the game save and quit by itself.
    Ask,
    Terminate,
    Kill,
}

/// Exit requests made to the current game. Only the player escalates, by holding MENU again.
#[derive(Debug, Default)]
pub struct ExitRequests {
    count: u32,
    last: Option<Instant>,
    /// The launcher that follows the game opens on the game switcher.
    pub to_switcher: bool,
}

impl ExitRequests {
    pub fn pending(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|last| now.duration_since(last) < SAVE_GRACE)
    }

    pub fn next(&mut self, now: Instant) -> Option<ExitStep> {
        if self.pending(now) {
            return None;
        }
        self.last = Some(now);
        self.count += 1;
        Some(match self.count {
            1 => ExitStep::Ask,
            2 => ExitStep::Terminate,
            _ => ExitStep::Kill,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Process {
    pid: i32,
    parent: i32,
    is_shell: bool,
}

/// The processes to signal so the game itself quits. Launch scripts are left alone while they wait
/// for the game, because they restore the audio server and CPU settings after it.
fn signal_targets(root: i32, processes: &[Process]) -> Vec<i32> {
    let mut tree = vec![root];
    let mut next = 0;
    while let Some(&pid) = tree.get(next) {
        tree.extend(
            processes
                .iter()
                .filter(|process| process.parent == pid && process.pid != pid)
                .map(|process| process.pid),
        );
        next += 1;
    }
    tree.retain(|&pid| {
        let waits_for_child = processes.iter().any(|process| process.parent == pid);
        let is_shell = processes
            .iter()
            .any(|process| process.pid == pid && process.is_shell);
        !(is_shell && waits_for_child)
    });
    tree
}

#[cfg(unix)]
fn running_processes() -> Vec<Process> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read(entry.path().join("stat")).ok()?;
            let parent = parent_pid(&String::from_utf8_lossy(&stat))?;
            let is_shell = std::fs::read_link(entry.path().join("exe"))
                .ok()
                .and_then(|exe| Some(exe.file_name()?.to_str()?.to_owned()))
                .is_some_and(|exe| matches!(exe.as_str(), "busybox" | "sh" | "ash" | "bash" | "dash"));
            Some(Process { pid, parent, is_shell })
        })
        .collect()
}

/// The command name in `/proc/PID/stat` may itself contain spaces and parentheses.
fn parent_pid(stat: &str) -> Option<i32> {
    stat.rsplit_once(')')?.1.split_ascii_whitespace().nth(1)?.parse().ok()
}

#[cfg(unix)]
pub fn signal_game(root: i32, signal: nix::sys::signal::Signal) {
    for pid in signal_targets(root, &running_processes()) {
        log::info!("sending {signal} to game process {pid}");
        if let Err(error) = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal) {
            log::warn!("failed to signal game process {pid}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn tap_opens_the_menu_and_never_exits() {
        let start = Instant::now();
        let mut gesture = MenuGesture::press(true, true, start);
        assert!(!gesture.take_hold(at(start, 699)));
        assert!(gesture.is_tap());
    }

    #[test]
    fn hold_exits_once_and_its_release_is_not_a_tap() {
        let start = Instant::now();
        let mut gesture = MenuGesture::press(true, true, start);
        assert_eq!(gesture.exit_at(), Some(at(start, 700)));
        assert!(gesture.take_hold(at(start, 700)));
        assert!(!gesture.is_tap());
        assert_eq!(gesture.exit_at(), None);
        assert!(!gesture.take_hold(at(start, 5000)));
    }

    #[test]
    fn chord_cancels_both_the_hold_and_the_tap() {
        let start = Instant::now();
        let mut gesture = MenuGesture::press(true, true, start);
        gesture.cancel();
        assert!(!gesture.take_hold(at(start, 5000)));
        assert!(!gesture.is_tap());

        let mut preheld = MenuGesture::press(false, true, start);
        assert!(!preheld.take_hold(at(start, 5000)));
        assert!(!preheld.is_tap());
    }

    #[test]
    fn hold_does_nothing_in_the_launcher_or_with_the_menu_open() {
        let start = Instant::now();
        let mut gesture = MenuGesture::press(true, false, start);
        assert_eq!(gesture.exit_at(), None, "no timer may run outside a game");
        assert!(!gesture.take_hold(at(start, 5000)));
        assert!(gesture.is_tap());
    }

    #[test]
    fn repeated_requests_wait_for_the_save_then_escalate() {
        let start = Instant::now();
        let mut requests = ExitRequests::default();
        assert!(!requests.pending(start));
        assert_eq!(requests.next(start), Some(ExitStep::Ask));
        assert!(requests.pending(at(start, 14_999)));
        assert_eq!(requests.next(at(start, 14_999)), None);
        assert_eq!(requests.next(at(start, 15_000)), Some(ExitStep::Terminate));
        assert_eq!(requests.next(at(start, 20_000)), None);
        assert_eq!(requests.next(at(start, 30_000)), Some(ExitStep::Kill));
    }

    fn process(pid: i32, parent: i32, is_shell: bool) -> Process {
        Process { pid, parent, is_shell }
    }

    #[test]
    fn only_the_game_is_signalled_below_its_launch_scripts() {
        let processes = [
            process(1, 0, false),
            process(50, 1, false),
            process(100, 50, true),
            process(101, 100, true),
            process(102, 101, false),
            process(60, 50, false),
        ];
        assert_eq!(signal_targets(100, &processes), [102]);
    }

    #[test]
    fn exec_launchers_starting_scripts_and_helper_shells_are_covered() {
        assert_eq!(signal_targets(100, &[process(100, 50, false)]), [100]);
        assert_eq!(signal_targets(100, &[process(100, 50, true)]), [100]);
        let terminal = [process(100, 50, false), process(101, 100, true)];
        assert_eq!(signal_targets(100, &terminal), [100, 101]);
        assert_eq!(signal_targets(100, &[]), [100]);
    }

    #[test]
    fn parent_pid_survives_hostile_command_names() {
        assert_eq!(parent_pid("876 (alliumd.optim-1) S 793 793 564"), Some(793));
        assert_eq!(parent_pid("9 (a) b (c) R 12 1 1"), Some(12));
        assert_eq!(parent_pid(""), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminating_a_scripted_game_lets_the_scripts_clean_up() {
        let mut script = std::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sh -c 'sleep 30; exit 7'; echo $?"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let start = Instant::now();
        signal_game(script.id() as i32, nix::sys::signal::Signal::SIGTERM);
        let mut output = String::new();
        std::io::Read::read_to_string(&mut script.stdout.take().unwrap(), &mut output).unwrap();
        assert!(script.wait().unwrap().success());
        assert_eq!(output.trim(), "7", "both scripts must run past the game");
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
