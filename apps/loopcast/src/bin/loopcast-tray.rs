//! loopcast 的托盘程序：没有命令行窗口，常驻在通知区域（任务栏右下角）。
//!
//! 它和 `loopcast run` 用的是同一个引擎（`loopcast::daily::serve`），参数也相同，
//! 区别只在外壳：指令来自托盘菜单，引擎说的话写进日志文件。
//!
//! 推送到哪台音箱：启动时扫描局域网，菜单里列出找到的 AirPlay 设备，点哪台就推到哪台，
//! 选择会记住。第一次运行时如果恰好只有一台可用的，就直接用它。`--to` 可以强行指定。
//!
//! 界面部分只在 Windows 上、并且开启 `tray` 特性时才编译。
//!
//! 注意：界面部分无法在 Claude 的开发环境里编译或运行，只用替身库检查过类型。

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(all(windows, feature = "tray"))]
fn main() {
    app::main();
}

#[cfg(not(all(windows, feature = "tray")))]
fn main() {
    eprintln!("托盘程序需要 Windows，并在编译时开启 tray 特性。");
    std::process::exit(2);
}

#[cfg(all(windows, feature = "tray"))]
mod app {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command as Process, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use loopcast::daily::{self, Command, Observer, Settings, Status};
    use loopcast::option;
    use loopcast_airplay::WireLog;
    use loopcast_airplay::discovery;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIconBuilder};
    use windows::Win32::System::SystemInformation::GetLocalTime;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PM_REMOVE, PeekMessageW,
        TranslateMessage,
    };
    use windows::core::HSTRING;

    /// 界面线程多久醒一次：处理窗口消息、菜单点击，刷新图标。
    const TICK: Duration = Duration::from_millis(30);
    /// 让引擎停下时最多等这么久（它可能正卡在一次连接里）。
    const QUIT_PATIENCE: Duration = Duration::from_secs(5);
    /// 扫描局域网用多久。
    const SCAN_TIME: Duration = Duration::from_secs(3);
    /// 日志文件超过这么大，启动时就把它改名留作上一份，重新开始写。
    const LOG_LIMIT: u64 = 1024 * 1024;
    /// 开机自启登记在注册表的这个位置（只影响当前用户）。
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE: &str = "loopcast";
    /// 启动子进程时不要弹出命令行窗口。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// 程序自己的数据目录：日志和记住的选择都放这里。
    fn data_folder() -> PathBuf {
        let folder = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("loopcast");
        let _ = std::fs::create_dir_all(&folder);
        folder
    }

    /// 上次在菜单里选的音箱。
    fn saved_target() -> Option<String> {
        let text = std::fs::read_to_string(data_folder().join("device.txt")).ok()?;
        let name = text.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    fn save_target(name: &str) {
        let _ = std::fs::write(data_folder().join("device.txt"), name);
    }

    /// 日志文件。每行前面带本地时间。
    struct LogFile {
        path: PathBuf,
        file: Mutex<Option<File>>,
    }

    impl LogFile {
        fn open() -> Self {
            let folder = data_folder();
            let path = folder.join("loopcast.log");
            if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > LOG_LIMIT) {
                let _ = std::fs::rename(&path, folder.join("loopcast.old.log"));
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok();
            Self {
                path,
                file: Mutex::new(file),
            }
        }

        fn line(&self, message: &str) {
            // SAFETY：GetLocalTime 没有参数，只是读系统时钟。
            let now = unsafe { GetLocalTime() };
            let mut file = self
                .file
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(file) = file.as_mut() {
                let _ = writeln!(
                    file,
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {message}",
                    now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
                );
            }
        }
    }

    /// 一个正在跑的引擎，以及界面线程和它打交道要用的东西。
    struct Engine {
        target: String,
        commands: Sender<Command>,
        status: Arc<Mutex<Status>>,
        finished: Arc<AtomicBool>,
    }

    impl Engine {
        fn status(&self) -> Status {
            *self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    /// 引擎线程那一头：话写进日志，状态记下来给界面看。每个引擎有自己的状态，
    /// 这样换音箱时旧引擎收尾，不会盖掉新引擎的状态。
    struct Reporter {
        log: Arc<LogFile>,
        status: Arc<Mutex<Status>>,
    }

    impl Observer for Reporter {
        fn log(&self, message: &str) {
            self.log.line(message);
        }

        fn status(&self, status: Status) {
            *self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = status;
        }
    }

    fn start_engine(base: &Settings, target: String, log: &Arc<LogFile>) -> Engine {
        log.line(&format!(
            "推送到 `{target}`，播放延迟 {} 毫秒。",
            base.delay.as_millis()
        ));
        let settings = Settings {
            target: target.clone(),
            ..base.clone()
        };
        let (commands, receiver) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::Connecting));
        let finished = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let reporter = Reporter {
                log: log.clone(),
                status: status.clone(),
            };
            let finished = finished.clone();
            move || {
                daily::serve(&settings, &receiver, &reporter);
                finished.store(true, Ordering::Relaxed);
            }
        });
        Engine {
            target,
            commands,
            status,
            finished,
        }
    }

    /// 让一个引擎停下，等它收尾（把音箱让出来）。等不到就不等了，它自己会停。
    fn stop_engine(engine: Engine) {
        let _ = engine.commands.send(Command::Quit);
        let since = Instant::now();
        while !engine.finished.load(Ordering::Relaxed) && since.elapsed() < QUIT_PATIENCE {
            std::thread::sleep(TICK);
        }
    }

    /// 扫描到的一台设备。
    struct Found {
        name: String,
        /// 是否支持免密码的 transient 配对；不支持的我们连不上。
        usable: bool,
    }

    /// 在另一个线程里扫描局域网，结果放进 `results` 等界面线程来取。
    fn start_scan(results: &Arc<Mutex<Option<Vec<Found>>>>, log: &Arc<LogFile>) {
        let results = results.clone();
        let log = log.clone();
        std::thread::spawn(move || {
            let mut found: Vec<Found> = match discovery::discover(SCAN_TIME) {
                Ok(devices) => devices
                    .iter()
                    .map(|device| Found {
                        name: device.name.clone(),
                        usable: device.supports_transient_pairing(),
                    })
                    .collect(),
                Err(error) => {
                    log.line(&format!("扫描局域网失败：{error}"));
                    Vec::new()
                }
            };
            found.sort_by(|a, b| a.name.cmp(&b.name));
            let names: Vec<&str> = found.iter().map(|device| device.name.as_str()).collect();
            log.line(&format!(
                "扫描到 {} 台 AirPlay 设备：{}",
                found.len(),
                names.join("、")
            ));
            *results
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(found);
        });
    }

    /// 没有命令行窗口，出了没法继续的错只能弹一个对话框。
    fn fatal(message: &str) {
        // SAFETY：两个字符串在调用期间一直有效；没有父窗口。
        unsafe {
            let _ = MessageBoxW(
                None,
                &HSTRING::from(message),
                &HSTRING::from("loopcast"),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    /// 处理完本线程积压的窗口消息。托盘图标和它的菜单靠这些消息工作。
    fn pump_messages() {
        let mut message = MSG::default();
        // SAFETY：`message` 是本地变量；窗口参数为空表示取本线程所有窗口的消息。
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    /// 画一个纯色圆点当图标：绿色在推送，黄色在连接、重试或扫描，灰色停着。
    fn icon(status: Status) -> Option<Icon> {
        const SIZE: u32 = 32;
        let [red, green, blue] = match status {
            Status::Streaming => [46, 160, 67],
            Status::Connecting | Status::Retrying => [219, 154, 4],
            Status::TakenOver | Status::Paused | Status::Stopped => [128, 128, 128],
        };
        let centre = SIZE as f32 / 2.0;
        let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
        for y in 0..SIZE {
            for x in 0..SIZE {
                let dx = x as f32 + 0.5 - centre;
                let dy = y as f32 + 0.5 - centre;
                let distance = (dx * dx + dy * dy).sqrt();
                // 半径 14 的圆，边缘留一个像素的过渡。
                let alpha = ((14.5 - distance).clamp(0.0, 1.0) * 255.0) as u8;
                rgba.extend_from_slice(&[red, green, blue, alpha]);
            }
        }
        Icon::from_rgba(rgba, SIZE, SIZE).ok()
    }

    fn toggle_text(status: Status) -> &'static str {
        match status {
            Status::TakenOver | Status::Paused => "继续",
            _ => "暂停（把音箱让出来）",
        }
    }

    fn autostart_text(enabled: bool) -> &'static str {
        if enabled {
            "开机自启：已开启（点击关闭）"
        } else {
            "开机自启：未开启（点击开启）"
        }
    }

    /// 调用系统自带的 reg 命令读写注册表，返回是否成功。
    fn reg(arguments: &[&str]) -> bool {
        Process::new("reg")
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .is_ok_and(|status| status.success())
    }

    fn autostart_enabled() -> bool {
        reg(&["query", RUN_KEY, "/v", RUN_VALUE])
    }

    /// 开机自启时要执行的命令行：当前这个程序的完整路径，加上这次启动用的参数。
    fn startup_command(arguments: &[String]) -> Option<String> {
        let program = std::env::current_exe().ok()?;
        let mut line = format!("\"{}\"", program.display());
        for argument in arguments {
            line.push(' ');
            if argument.contains(' ') {
                line.push_str(&format!("\"{argument}\""));
            } else {
                line.push_str(argument);
            }
        }
        Some(line)
    }

    fn set_autostart(enable: bool, arguments: &[String]) -> bool {
        if !enable {
            return reg(&["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]);
        }
        match startup_command(arguments) {
            Some(line) => reg(&[
                "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &line, "/f",
            ]),
            None => false,
        }
    }

    /// 菜单里需要认出点击、或者之后要改文字的那些项。
    struct Items {
        /// 每台音箱一项，连同它的名称。
        devices: Vec<(MenuItem, String)>,
        rescan: MenuItem,
        toggle: MenuItem,
        autostart: MenuItem,
        open_log: MenuItem,
        quit: MenuItem,
    }

    /// 按当前的情况搭一份菜单。音箱列表变了、选中的变了，就整份重搭。
    fn build_menu(
        found: &[Found],
        selected: Option<&str>,
        scanning: bool,
        engine: Option<&Engine>,
    ) -> Option<(Menu, Items)> {
        let menu = Menu::new();
        let mut devices = Vec::new();

        // 选中的那台如果这次没扫描到（比如它暂时离线），也列出来。
        if let Some(name) = selected
            && !found.iter().any(|device| device.name == name)
        {
            let text = if scanning {
                format!("✓ {name}")
            } else {
                format!("✓ {name}（这次没有扫描到）")
            };
            let item = MenuItem::new(text, true, None);
            menu.append(&item).ok()?;
            devices.push((item, name.to_string()));
        }
        for device in found {
            let text = if selected == Some(device.name.as_str()) {
                format!("✓ {}", device.name)
            } else if device.usable {
                device.name.clone()
            } else {
                format!("{}（不支持免密码配对）", device.name)
            };
            let item = MenuItem::new(text, device.usable, None);
            menu.append(&item).ok()?;
            devices.push((item, device.name.clone()));
        }
        if devices.is_empty() && !scanning {
            menu.append(&MenuItem::new("没有找到 AirPlay 设备", false, None))
                .ok()?;
        }
        let rescan_text = if scanning {
            "正在扫描……"
        } else {
            "重新扫描"
        };
        let rescan = MenuItem::new(rescan_text, !scanning, None);
        let status = engine.map_or(Status::Stopped, Engine::status);
        let toggle = MenuItem::new(toggle_text(status), engine.is_some(), None);
        let autostart = MenuItem::new(autostart_text(autostart_enabled()), true, None);
        let open_log = MenuItem::new("打开日志", true, None);
        let quit = MenuItem::new("退出", true, None);
        menu.append_items(&[
            &rescan,
            &PredefinedMenuItem::separator(),
            &toggle,
            &PredefinedMenuItem::separator(),
            &autostart,
            &open_log,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .ok()?;
        Some((
            menu,
            Items {
                devices,
                rescan,
                toggle,
                autostart,
                open_log,
                quit,
            },
        ))
    }

    pub fn main() {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        // 先把参数检查一遍；推送到哪台音箱稍后再定。
        let mut base = match Settings::from_args(String::new(), &arguments) {
            Ok(settings) => settings,
            Err(error) => {
                fatal(&format!("{error}\n\n用法：loopcast-tray {}", daily::USAGE));
                return;
            }
        };
        let log = Arc::new(LogFile::open());
        log.line("托盘程序启动。");
        // 没有命令行窗口，--wire-log 的内容也写进日志文件。
        if base.wire_log.is_some() {
            let log = log.clone();
            base.wire_log = Some(Arc::new(move |text: &str| log.line(text)) as WireLog);
        }

        // 推送到哪台：--to 指定的优先，其次是上次在菜单里选的；都没有就等扫描结果。
        let mut selected: Option<String> = option(&arguments, "--to")
            .map(str::to_string)
            .or_else(saved_target);
        let mut engine: Option<Engine> = selected
            .clone()
            .map(|target| start_engine(&base, target, &log));

        let scan_results: Arc<Mutex<Option<Vec<Found>>>> = Arc::default();
        let mut found: Vec<Found> = Vec::new();
        let mut scanning = true;
        start_scan(&scan_results, &log);

        // 托盘图标和菜单。它们只能在创建它们的线程（也就是这里的主线程）上使用。
        let Some((menu, mut items)) =
            build_menu(&found, selected.as_deref(), scanning, engine.as_ref())
        else {
            fatal("创建托盘菜单失败。");
            return;
        };
        let Some(first_icon) = icon(Status::Connecting) else {
            fatal("创建托盘图标失败。");
            return;
        };
        let tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("loopcast")
            .with_icon(first_icon)
            .build()
        {
            Ok(tray) => tray,
            Err(error) => {
                fatal(&format!("创建托盘图标失败：{error}"));
                return;
            }
        };

        let mut shown = String::new();
        let mut quitting: Option<Instant> = None;
        'ui: loop {
            pump_messages();
            let mut rebuild = false;

            // 扫描结果到了。
            let scanned = scan_results
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(list) = scanned {
                found = list;
                scanning = false;
                rebuild = true;
                // 还没有选过音箱，而且恰好只有一台可用：就是它了。
                let usable: Vec<&Found> = found.iter().filter(|device| device.usable).collect();
                if selected.is_none()
                    && let [only] = usable.as_slice()
                {
                    let name = only.name.clone();
                    log.line(&format!("只找到一台可用的音箱，自动选中 `{name}`。"));
                    save_target(&name);
                    engine = Some(start_engine(&base, name.clone(), &log));
                    selected = Some(name);
                }
            }

            while let Ok(event) = MenuEvent::receiver().try_recv() {
                let id = &event.id;
                let picked = items
                    .devices
                    .iter()
                    .find(|(item, _)| item.id() == id)
                    .map(|(_, name)| name.clone());
                if let Some(name) = picked {
                    if selected.as_deref() != Some(name.as_str()) {
                        if let Some(old) = engine.take() {
                            stop_engine(old);
                        }
                        save_target(&name);
                        engine = Some(start_engine(&base, name.clone(), &log));
                        selected = Some(name);
                        rebuild = true;
                    }
                } else if id == items.rescan.id() {
                    if !scanning {
                        scanning = true;
                        start_scan(&scan_results, &log);
                        rebuild = true;
                    }
                } else if id == items.toggle.id() {
                    if let Some(engine) = &engine {
                        let command = match engine.status() {
                            Status::TakenOver | Status::Paused => Command::Resume,
                            _ => Command::Pause,
                        };
                        let _ = engine.commands.send(command);
                    }
                } else if id == items.autostart.id() {
                    let enable = !autostart_enabled();
                    if set_autostart(enable, &arguments) {
                        log.line(if enable {
                            "已开启开机自启。"
                        } else {
                            "已关闭开机自启。"
                        });
                    } else {
                        log.line("修改开机自启失败。");
                    }
                    items
                        .autostart
                        .set_text(autostart_text(autostart_enabled()));
                } else if id == items.open_log.id() {
                    let _ = Process::new("notepad.exe").arg(&log.path).spawn();
                } else if id == items.quit.id() {
                    match &engine {
                        Some(engine) => {
                            let _ = engine.commands.send(Command::Quit);
                            quitting = Some(Instant::now());
                        }
                        None => break 'ui,
                    }
                }
            }

            if rebuild {
                if let Some((menu, rebuilt)) =
                    build_menu(&found, selected.as_deref(), scanning, engine.as_ref())
                {
                    tray.set_menu(Some(Box::new(menu)));
                    items = rebuilt;
                }
                shown.clear();
            }

            // 提示文字、图标颜色、"暂停/继续"跟着状态变。
            let (text, status) = match &engine {
                Some(engine) => (engine.status().describe(&engine.target), engine.status()),
                None if scanning => ("正在扫描局域网里的音箱".to_string(), Status::Connecting),
                None => ("还没有选音箱，请点图标选择".to_string(), Status::Stopped),
            };
            if text != shown {
                let _ = tray.set_tooltip(Some(format!("loopcast：{text}")));
                let _ = tray.set_icon(icon(status));
                items.toggle.set_text(toggle_text(status));
                shown = text;
            }

            if engine
                .as_ref()
                .is_some_and(|engine| engine.finished.load(Ordering::Relaxed))
            {
                break;
            }
            if quitting.is_some_and(|since| since.elapsed() >= QUIT_PATIENCE) {
                log.line("引擎没有及时停下，直接退出。");
                break;
            }
            std::thread::sleep(TICK);
        }
        log.line("托盘程序退出。");
        drop(tray);
    }
}
