use std::cell::RefCell;
use std::os::unix::process::ExitStatusExt;
use std::rc::Rc;
use std::time::Duration;

use super::*;
use crate::game_exit::EXIT_HOLD;

/// Answers on RetroArch's command port and records what the daemon sends.
struct FakeRetroArch {
    commands: Rc<RefCell<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeRetroArch {
    async fn start(answers: bool) -> Self {
        let socket = tokio::net::UdpSocket::bind(common::constants::RETROARCH_UDP_SOCKET)
            .await
            .unwrap();
        let commands = Rc::new(RefCell::new(Vec::new()));
        let log = commands.clone();
        let task = tokio::task::spawn_local(async move {
            let mut buffer = [0; 128];
            loop {
                let (len, from) = socket.recv_from(&mut buffer).await.unwrap();
                let command = String::from_utf8_lossy(&buffer[..len]).into_owned();
                if answers && command == "GET_INFO" {
                    socket.send_to(b"GET_INFO 1 0 NO 0", from).await.unwrap();
                }
                log.borrow_mut().push(command);
            }
        });
        Self { commands, task }
    }

    async fn take(&self) -> Vec<String> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.commands.take()
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

struct Game {
    daemon: AlliumD<DefaultPlatform>,
    menu_rx: mpsc::Receiver<MenuRequest>,
    _done: tokio::sync::mpsc::UnboundedSender<()>,
}

impl Game {
    fn running(has_menu: bool) -> Self {
        GameInfo { name: "Game".into(), has_menu, ..Default::default() }.save().unwrap();
        Self::new()
    }

    fn new() -> Self {
        let (tx, menu_rx) = mpsc::channel();
        let (_done, done_rx) = tokio::sync::mpsc::unbounded_channel();
        let daemon = AlliumD {
            platform: DefaultPlatform::new().unwrap(),
            main: Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap(),
            menu: MenuHandle { tx, done_rx, _handle: std::thread::spawn(|| Ok(())) },
            menu_open: false,
            menu_available: true,
            theme_runtime: None,
            keys: EnumMap::default(),
            menu_gesture: MenuGesture::default(),
            exit_requests: ExitRequests::default(),
            is_terminating: false,
            state: AlliumDState::new(),
            saves: StateSaves::default(),
            locale: Locale::new("en-US"),
            power_settings: PowerSettings::default(),
            power_key: PowerKey::default(),
            osd: Osd::new(Stylesheet::new()),
        };
        Self { daemon, menu_rx, _done }
    }

    async fn press(&mut self, key: Key) {
        self.daemon.handle_key_event(KeyEvent::Pressed(key)).await.unwrap();
    }

    async fn release(&mut self, key: Key) {
        self.daemon.handle_key_event(KeyEvent::Released(key)).await.unwrap();
    }

    fn panel_opened(&self) -> bool {
        self.menu_rx.try_iter().any(|request| matches!(request, MenuRequest::Open(_)))
    }

    fn is_alive(&mut self) -> bool {
        self.daemon.main.try_wait().unwrap().is_none()
    }
}

// The command port and the game info file are shared by the whole process.
static PORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(start_paused = true)]
async fn muted_volume_and_brightness_survive_restart_without_quit() {
    let _port = PORT.lock().await;
    let path = std::env::temp_dir().join(format!("controls-{}.json", std::process::id()));
    let mut game = Game::new();
    game.daemon.state.volume = 1;
    game.press(Key::VolDown).await;
    game.release(Key::VolDown).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    game.press(Key::Menu).await;
    game.press(Key::Down).await;
    let early = tokio::time::timeout(Duration::from_millis(1500), game.daemon.saves.due());
    assert!(early.await.is_err());
    game.daemon.saves.due().await;
    game.daemon.saves.start(&game.daemon.state, &path);
    game.daemon.saves.finish().await;
    drop(game);
    let state = AlliumDState::load_from(&path).unwrap();
    assert_eq!((state.volume, state.brightness), (0, 45));
    fs::remove_file(path).unwrap();
}

fn launcher_args(to_switcher: bool) -> Vec<String> {
    launcher_command(to_switcher)
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn only_a_switcher_exit_starts_the_launcher_on_the_switcher() {
    assert_eq!(launcher_args(true), ["--switcher"]);
    assert!(launcher_args(false).is_empty());
    assert!(!ExitRequests::default().to_switcher);
}

#[tokio::test(flavor = "current_thread")]
async fn menu_chords_in_a_running_game() {
    let _port = PORT.lock().await;
    tokio::task::LocalSet::new()
        .run_until(async {
            let retroarch = FakeRetroArch::start(true).await;

            // Menu + Select saves and quits once, and its releases do not open the panel.
            let mut game = Game::running(true);
            game.press(Key::Menu).await;
            game.press(Key::Select).await;
            assert_eq!(retroarch.take().await, ["GET_INFO", "PAUSE", "QUIT"]);
            assert!(game.daemon.exit_requests.to_switcher);
            game.release(Key::Select).await;
            game.press(Key::Select).await;
            game.release(Key::Select).await;
            game.release(Key::Menu).await;
            assert!(retroarch.take().await.is_empty(), "the save must not be disturbed");
            assert!(!game.panel_opened());
            assert!(game.is_alive(), "RetroArch quits by itself after saving");

            // Holding Menu still leaves the game, but not to the switcher.
            let mut game = Game::running(true);
            game.press(Key::Menu).await;
            let held = Instant::now() + EXIT_HOLD;
            assert!(game.daemon.menu_gesture.take_hold(held));
            game.daemon.request_game_exit(false).await;
            assert_eq!(retroarch.take().await, ["GET_INFO", "PAUSE", "QUIT"]);
            assert!(!game.daemon.exit_requests.to_switcher);
            game.release(Key::Menu).await;
            assert!(!game.panel_opened());

            // A Menu tap still opens the panel, whose Quit goes where it always went.
            let mut game = Game::running(true);
            game.daemon.exit_requests.to_switcher = true;
            game.press(Key::Menu).await;
            game.release(Key::Menu).await;
            assert_eq!(retroarch.take().await, ["GET_INFO", "PAUSE"]);
            assert!(game.panel_opened());
            assert!(!game.daemon.exit_requests.to_switcher);

            // RetroArch's own chords and Menu + Power neither leave the game nor open the panel.
            for key in [Key::R, Key::L, Key::R2, Key::L2, Key::X, Key::Start, Key::Power] {
                let mut game = Game::running(true);
                game.press(Key::Menu).await;
                game.press(key).await;
                assert_eq!(game.daemon.menu_gesture.exit_at(), None, "{key:?}");
                if key != Key::Power {
                    // The release takes a screenshot with a tool the host does not have.
                    game.release(key).await;
                    game.release(Key::Menu).await;
                }
                assert!(retroarch.take().await.is_empty(), "{key:?}");
                assert!(!game.panel_opened(), "{key:?}");
                assert!(game.is_alive(), "{key:?}");
            }

            // Menu + d-pad still sets brightness and volume.
            let mut game = Game::running(true);
            let (volume, brightness) = (game.daemon.state.volume, game.daemon.state.brightness);
            game.press(Key::Menu).await;
            game.press(Key::Left).await;
            game.press(Key::Down).await;
            game.release(Key::Menu).await;
            assert_eq!(game.daemon.state.volume, volume - 1);
            assert_eq!(game.daemon.state.brightness, brightness - 5);
            assert!(retroarch.take().await.iter().all(|command| command.starts_with("SHOW_MSG")));
            assert!(!game.panel_opened());

            // Select alone, and Menu + Select outside a RetroArch game, do nothing.
            let mut game = Game::running(true);
            game.press(Key::Select).await;
            let mut app = Game::running(false);
            app.press(Key::Menu).await;
            app.press(Key::Select).await;
            GameInfo::delete().unwrap();
            app.release(Key::Select).await;
            app.press(Key::Select).await;
            assert!(retroarch.take().await.is_empty());
            assert!(game.is_alive() && app.is_alive());
            assert!(!app.daemon.exit_requests.to_switcher);
            retroarch.stop().await;

            // A game that does not answer is terminated, and still leads to the switcher.
            let retroarch = FakeRetroArch::start(false).await;
            let mut game = Game::running(true);
            game.press(Key::Menu).await;
            game.press(Key::Select).await;
            assert_eq!(retroarch.take().await, ["GET_INFO"]);
            let status = tokio::time::timeout(Duration::from_secs(5), game.daemon.main.wait()).await;
            assert_eq!(status.unwrap().unwrap().signal(), Some(Signal::SIGTERM as i32));
            assert!(game.daemon.exit_requests.to_switcher);
            retroarch.stop().await;
            GameInfo::delete().unwrap();
        })
        .await;
}
