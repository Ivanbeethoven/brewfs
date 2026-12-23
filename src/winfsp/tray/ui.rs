//! All HWNDs, controls, menus and shell calls stay on one message-loop thread.
//! The window procedure posts actions instead of borrowing Rust state across
//! synchronous Win32 callbacks, which can be reentrant.
use super::super::control::protocol::{LockState, LockStatus};
use super::model::{self, History, Kind, Notice};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, StationsAndDesktops::*},
    UI::{Controls::*, Shell::*, WindowsAndMessaging::*},
};
use windows_sys::core::{PCWSTR, w};

const TRAY: u32 = WM_APP + 41;
const RELAY: u32 = WM_APP + 43;
const REBUILD: u32 = WM_APP + 44;
static RESTART: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
use std::sync::Arc;
use std::sync::atomic::Ordering::{Acquire, Release};

pub(super) fn signal(interest: &super::Interest, stop: bool) {
    let hwnd = interest.hwnd.load(Acquire);
    if !hwnd.is_null() {
        // Only numeric UI messages cross threads. No Rust pointers in the queue.
        unsafe {
            if stop {
                PostMessageW(hwnd, WM_CANCELMODE, 0, 0);
                PostMessageW(hwnd, ACTION, EXIT, 0);
            } else {
                PostMessageW(hwnd, WM_TIMER, 1, 0);
            }
        }
    }
}
const ACTION: u32 = WM_APP + 42;
const SHOW: usize = 1;
const PAUSE: usize = 2;
const EXIT: usize = 3;
const COPY: usize = 4;
const FOLDER: usize = 5;
const CLOSE: usize = 6;
const NEXT: usize = 7;
const REPLAY: usize = 8;
const BACK: usize = 9;
const WIDTH: i32 = 790;

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn fixed<const N: usize>(value: &str) -> [u16; N] {
    let mut text = [0; N];
    for (to, from) in text[..N - 1].iter_mut().zip(value.encode_utf16()) {
        *to = from;
    }
    if (0xd800..=0xdbff).contains(&text[N - 2]) {
        text[N - 2] = 0;
    }
    text
}

pub(super) fn interactive() -> bool {
    let mut flags = USEROBJECTFLAGS::default();
    // SAFETY: the process owns this station; the output buffer matches UOI_FLAGS.
    unsafe {
        GetUserObjectInformationW(
            GetProcessWindowStation(),
            UOI_FLAGS,
            (&raw mut flags).cast(),
            size_of_val(&flags) as u32,
            null_mut(),
        ) != 0
            && flags.dwFlags & WSF_VISIBLE as u32 != 0
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: called only by User32 with the window's own message parameters.
    unsafe {
        match msg {
            TRAY => {
                PostMessageW(hwnd, RELAY, wp, lp);
            }
            m if m != 0 && m == RESTART.load(Acquire) => {
                PostMessageW(hwnd, REBUILD, 0, 0);
            }
            WM_CLOSE => {
                PostMessageW(hwnd, ACTION, CLOSE, 0);
            }
            WM_COMMAND => {
                PostMessageW(hwnd, ACTION, wp & 0xffff, 0);
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    0
}

fn set_text(hwnd: HWND, text: &str) {
    // SAFETY: the UI thread owns the control, which copies the string.
    unsafe {
        SetWindowTextW(hwnd, wide(text).as_ptr());
    }
}

fn child(
    parent: HWND,
    class: PCWSTR,
    id: usize,
    text: &str,
    style: u32,
    area: [i32; 4],
) -> std::io::Result<HWND> {
    let [x, y, width, height] = area;
    // SAFETY: class is a built-in window class; strings are valid during creation.
    unsafe {
        let h = CreateWindowExW(
            0,
            class,
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            x,
            y,
            width,
            height,
            parent,
            id as HMENU,
            GetModuleHandleW(null()),
            null(),
        );
        if h.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        SendMessageW(h, WM_SETFONT, GetStockObject(DEFAULT_GUI_FONT) as usize, 1);
        Ok(h)
    }
}

struct Window {
    hwnd: HWND,
    heading: HWND,
    list: HWND,
    preview: HWND,
    pause: HWND,
    paths: Vec<String>,
    tip: String,
    warning: bool,
    registered: bool,
    paused: bool,
    interest: Arc<super::Interest>,
    demo: bool,
    step: usize,
    next: Instant,
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: all resources are owned by this thread. LoadIconW returns
        // shared icons; DestroyWindow also disposes child windows and timers.
        unsafe {
            if self.registered {
                Shell_NotifyIconW(NIM_DELETE, &self.icon());
            }
            DestroyWindow(self.hwnd);
        }
        eprintln!("[brewfs-winfsp] native tray stopped");
    }
}

impl Window {
    fn create(pid: u32, demo: bool, interest: Arc<super::Interest>) -> std::io::Result<Self> {
        let class = wide(&format!("BrewFS.LockTray.{pid}"));
        let title = wide(if demo {
            "BrewFS  ·  通知演示"
        } else {
            "BrewFS  ·  文件占用"
        });
        // SAFETY: class and title live through the synchronous registration
        // and window creation. No Rust pointer is retained by User32.
        let hwnd = unsafe {
            let module = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hIcon: LoadIconW(null_mut(), IDI_INFORMATION),
                hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(std::io::Error::last_os_error());
            }
            let init = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES,
            };
            InitCommonControlsEx(&init);
            let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
            let mut area = RECT {
                left: 0,
                top: 0,
                right: WIDTH,
                bottom: 405,
            };
            AdjustWindowRect(&mut area, style, 0);
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                area.right - area.left,
                area.bottom - area.top,
                null_mut(),
                null_mut(),
                module,
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut ui = Self {
            hwnd,
            heading: null_mut(),
            list: null_mut(),
            preview: null_mut(),
            pause: null_mut(),
            paths: Vec::new(),
            tip: "BrewFS".into(),
            warning: false,
            registered: false,
            paused: false,
            interest,
            demo,
            step: 0,
            next: Instant::now(),
        };
        // SS_NOPREFIX keeps ampersands in filenames literal.
        ui.heading = child(hwnd, w!("STATIC"), 0, "连接中…", 0x80, [18, 16, 754, 24])?;
        ui.list = child(
            hwnd,
            WC_LISTVIEWW,
            20,
            "",
            WS_BORDER
                | WS_TABSTOP
                | LVS_REPORT
                | LVS_SINGLESEL
                | LVS_SHOWSELALWAYS
                | LVS_NOSORTHEADER,
            [16, 45, 758, 191],
        )?;
        ui.preview = child(
            hwnd,
            w!("STATIC"),
            0,
            "写入发生冲突时将在此显示最新提醒。",
            0x80,
            [20, 253, 748, 86],
        )?;
        let buttons = if demo {
            [
                (BACK, "上一条"),
                (NEXT, "下一条"),
                (REPLAY, "重放本条"),
                (PAUSE, "暂停轮播"),
                (EXIT, "退出演示"),
            ]
        } else {
            [
                (COPY, "复制路径"),
                (FOLDER, "打开所在目录"),
                (PAUSE, "暂停通知"),
                (CLOSE, "收起到托盘"),
                (EXIT, "退出托盘"),
            ]
        };
        for (i, (id, caption)) in buttons.into_iter().enumerate() {
            let button = child(
                hwnd,
                w!("BUTTON"),
                id,
                caption,
                WS_TABSTOP,
                [16 + 154 * i as i32, 351, 142, 36],
            )?;
            if id == PAUSE {
                ui.pause = button;
            }
        }
        // SAFETY: ListView copies column text before SendMessageW returns.
        unsafe {
            SendMessageW(
                ui.list,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                0,
                LVS_EX_FULLROWSELECT as isize,
            );
            for (i, (name, width)) in [
                ("文件", 263),
                ("状态", 108),
                ("占用端", 206),
                ("开始 / 首次冲突", 152),
            ]
            .iter()
            .enumerate()
            {
                let mut text = wide(name);
                let col = LVCOLUMNW {
                    mask: LVCF_WIDTH | LVCF_TEXT,
                    cx: *width,
                    pszText: text.as_mut_ptr(),
                    ..Default::default()
                };
                SendMessageW(ui.list, LVM_INSERTCOLUMNW, i, (&raw const col) as isize);
            }
            // The 5-second watchdog covers a lost message or Explorer restart.
            if SetTimer(hwnd, 1, if demo { 300 } else { 5000 }, None) == 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        ui.register();
        Ok(ui)
    }

    fn icon(&self) -> NOTIFYICONDATAW {
        let image = if self.warning {
            IDI_WARNING
        } else {
            IDI_INFORMATION
        };
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: TRAY,
            // SAFETY: shared system icon ID, owned by Windows.
            hIcon: unsafe { LoadIconW(null_mut(), image) },
            szTip: fixed(&self.tip),
            ..Default::default()
        }
    }

    fn register(&mut self) {
        // SAFETY: shell copies the complete structure during the call.
        self.registered = unsafe { Shell_NotifyIconW(NIM_ADD, &self.icon()) != 0 };
        if self.registered {
            eprintln!("[brewfs-winfsp] native tray ready");
        }
    }

    fn notify(&self, notice: &Notice) {
        let prefix = if self.demo { "演示 · " } else { "" };
        set_text(
            self.preview,
            &format!(
                "{prefix}{}\r\n\r\n{}",
                notice.title,
                notice.text.replace('\n', "\r\n")
            ),
        );
        if !self.registered || (self.paused && !self.demo) {
            return;
        }
        let data = NOTIFYICONDATAW {
            uFlags: NIF_INFO,
            szInfoTitle: fixed(&format!("{prefix}{}", notice.title)),
            szInfo: fixed(&notice.text),
            dwInfoFlags: if matches!(
                notice.kind,
                Kind::Blocked | Kind::Stale | Kind::Offline | Kind::Unknown
            ) {
                NIIF_WARNING
            } else {
                NIIF_INFO
            },
            ..self.icon()
        };
        // SAFETY: neither a pointer to Rust state nor a borrowed buffer escapes.
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    fn selected(&self) -> Option<&String> {
        // SAFETY: a -1 result maps to an out-of-bounds index.
        let index = unsafe {
            SendMessageW(
                self.list,
                LVM_GETNEXTITEM,
                usize::MAX,
                LVNI_SELECTED as isize,
            )
        };
        self.paths.get(index as usize)
    }

    fn render(&mut self, status: Option<&LockStatus>, notice: Option<&Notice>) {
        let selected = self.selected().cloned();
        self.paths.clear();
        // SAFETY: the list and all item text belong to this UI thread. The
        // synchronous messages finish before their buffers go out of scope.
        unsafe {
            SendMessageW(self.list, WM_SETREDRAW, 0, 0);
            SendMessageW(self.list, LVM_DELETEALLITEMS, 0, 0);
        }
        let mut blocked = 0;
        let mut stale = 0;
        let mut unknown = 0;
        if let Some(snapshot) = status {
            for (n, row) in snapshot.entries.iter().enumerate() {
                let path = if row.path.starts_with('/') {
                    format!(
                        "{}{}",
                        snapshot.mount_point.trim_end_matches(['\\', '/']),
                        row.path.replace('/', "\\")
                    )
                } else {
                    row.path.clone()
                };
                let (state, owner) = match row.state {
                    LockState::Mine => ("本机正在写", "当前挂载"),
                    LockState::VersionConflict => {
                        stale += 1;
                        ("版本冲突", "请另存为副本")
                    }
                    LockState::Unknown => {
                        unknown += 1;
                        ("状态未知", "—")
                    }
                    LockState::Released => ("已释放", "—"),
                    LockState::Blocked => {
                        blocked += 1;
                        (
                            "其他端占用",
                            if row.owner.is_empty() {
                                "未获取到名称"
                            } else {
                                row.owner.as_str()
                            },
                        )
                    }
                };
                let since = chrono::DateTime::from_timestamp_millis(row.since_ms)
                    .map(|t| {
                        t.with_timezone(&chrono::Local)
                            .format("%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_default();
                for (i, value) in [path.as_str(), state, owner, &since].iter().enumerate() {
                    let mut text = wide(value);
                    let item = LVITEMW {
                        mask: LVIF_TEXT | LVIF_STATE,
                        iItem: n as i32,
                        iSubItem: i as i32,
                        pszText: text.as_mut_ptr(),
                        stateMask: LVIS_SELECTED,
                        state: if selected.as_ref() == Some(&path) {
                            LVIS_SELECTED
                        } else {
                            0
                        },
                        ..Default::default()
                    };
                    let op = if i == 0 {
                        LVM_INSERTITEMW
                    } else {
                        LVM_SETITEMTEXTW
                    };
                    unsafe {
                        SendMessageW(self.list, op, n, (&raw const item) as isize);
                    }
                }
                self.paths.push(path);
            }
        }
        unsafe {
            SendMessageW(self.list, WM_SETREDRAW, 1, 0);
            InvalidateRect(self.list, null(), 1);
        }
        let summary = match status {
            None => "连接中断，状态未知".into(),
            Some(s) if !s.enabled => format!("{}  ·  未启用跨挂载写锁", s.mount_point),
            Some(s) => format!(
                "{}  ·  {stale} 个版本冲突，{} 个占用冲突，{} 个状态未知{}",
                s.mount_point,
                blocked,
                unknown,
                if s.partial {
                    "  ·  列表不完整"
                } else {
                    ""
                }
            ),
        };
        self.tip = format!("BrewFS · {summary}");
        self.warning = status.is_none() || unknown + blocked + stale > 0;
        let heading = if self.demo {
            format!(
                "演示  {}/{}    ·    {summary}    ·    虚构数据，不会挂载磁盘",
                self.step + 1,
                model::STEPS
            )
        } else {
            summary
        };
        set_text(self.heading, &heading);
        if self.registered {
            // SAFETY: the previously registered icon is updated synchronously.
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &self.icon());
            }
        }
        if let Some(notice) = notice {
            self.notify(notice);
        }
    }

    fn preview(&mut self, step: usize) {
        self.step = step % model::STEPS;
        let (status, notice) = model::preview(self.step, chrono::Utc::now().timestamp_millis());
        self.render(status.as_ref(), Some(&notice));
        self.next = Instant::now() + Duration::from_secs(6);
    }

    fn pause_label(&self) -> &'static str {
        match (self.demo, self.paused) {
            (true, true) => "继续轮播",
            (true, false) => "暂停轮播",
            (false, true) => "恢复通知",
            (false, false) => "暂停通知",
        }
    }

    fn action(&mut self, id: usize) -> bool {
        match id {
            EXIT => return false,
            CLOSE if self.demo => return false,
            CLOSE => {
                self.interest.visible.store(false, Release);
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            SHOW => {
                self.interest.visible.store(true, Release);
                self.interest.wake.notify_one();
                unsafe {
                    ShowWindow(self.hwnd, SW_RESTORE);
                    // A background launcher's STARTUPINFO can force the first
                    // ShowWindow call to use SW_HIDE.
                    if IsWindowVisible(self.hwnd) == 0 {
                        ShowWindow(self.hwnd, SW_SHOW);
                    }
                    SetForegroundWindow(self.hwnd);
                }
            }
            NEXT if self.demo => self.preview(self.step + 1),
            BACK if self.demo => self.preview(self.step + model::STEPS - 1),
            REPLAY if self.demo => self.preview(self.step),
            PAUSE => {
                self.paused = !self.paused;
                self.next = Instant::now() + Duration::from_secs(6);
                set_text(self.pause, self.pause_label());
            }
            COPY | FOLDER if !self.demo => {
                if let Some(path) = self.selected() {
                    if id == COPY {
                        if !copy_path(self.hwnd, path) {
                            set_text(self.preview, "无法访问剪贴板，请重试。");
                        }
                    } else if let Some(parent) = std::path::Path::new(path)
                        .parent()
                        .filter(|p| p.is_absolute())
                    {
                        // Only open a directory, never execute a file from the share.
                        let Some(root) = std::env::var_os("SystemRoot") else {
                            return true;
                        };
                        let explorer = std::path::Path::new(&root).join("explorer.exe");
                        if !explorer.is_absolute()
                            || std::process::Command::new(explorer)
                                .arg(parent)
                                .spawn()
                                .is_err()
                        {
                            set_text(self.preview, "无法打开所在目录，请检查挂载。");
                        }
                    }
                } else {
                    set_text(self.preview, "请先选择一个文件。");
                }
            }
            _ => {}
        }
        true
    }

    fn menu(&self) -> usize {
        // SAFETY: the menu is private and destroyed before returning the command.
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return 0;
            }
            AppendMenuW(menu, MF_STRING, SHOW, w!("查看文件占用"));
            AppendMenuW(menu, MF_STRING, PAUSE, wide(self.pause_label()).as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(
                menu,
                MF_STRING,
                EXIT,
                if self.demo {
                    w!("退出演示")
                } else {
                    w!("退出托盘（保留挂载）")
                },
            );
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            SetForegroundWindow(self.hwnd);
            let id = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                self.hwnd,
                null(),
            );
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            id as usize
        }
    }
}

fn copy_path(hwnd: HWND, value: &str) -> bool {
    let bytes = wide(value);
    // SAFETY: CF_UNICODETEXT requires movable, null-terminated UTF-16. Ownership
    // transfers to the clipboard only when SetClipboardData succeeds.
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        let block = GlobalAlloc(GMEM_MOVEABLE, size_of_val(bytes.as_slice()));
        let mut copied = false;
        if !block.is_null() {
            let dest = GlobalLock(block).cast::<u16>();
            if !dest.is_null() {
                dest.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                GlobalUnlock(block);
                copied = EmptyClipboard() != 0 && !SetClipboardData(13, block).is_null();
            }
            if !copied {
                GlobalFree(block);
            }
        }
        CloseClipboard();
        copied
    }
}

pub(super) fn run(
    pid: u32,
    mut rx: Option<watch::Receiver<Option<LockStatus>>>,
    interest: Arc<super::Interest>,
) -> anyhow::Result<()> {
    let class = wide(&format!("BrewFS.LockTray.{pid}"));
    // A desktop companion may run at logon just as the service creates its
    // own window. Keep a single icon for that mount on this desktop.
    let existing = unsafe { FindWindowW(class.as_ptr(), null()) };
    if !existing.is_null() {
        if rx.is_none() {
            unsafe {
                PostMessageW(existing, ACTION, SHOW, 0);
            }
        }
        return Ok(());
    }
    let mut ui = Window::create(pid, rx.is_none(), interest.clone())?;
    interest.hwnd.store(ui.hwnd, Release);
    signal(&interest, false);
    let mut history = History::default();
    let mut previous = None;
    let mut retry = Instant::now() + Duration::from_secs(5);
    RESTART.store(
        unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        Release,
    );
    if ui.demo {
        ui.preview(0);
        ui.action(SHOW);
    }
    let mut msg = MSG::default();
    // SAFETY: this thread owns the window and runs the normal Win32 message
    // pump. The procedure never dereferences application-managed pointers.
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        if msg.hwnd == ui.hwnd {
            match msg.message {
                WM_TIMER => {
                    if let Some(receiver) = rx.as_mut() {
                        match receiver.has_changed() {
                            Err(_) => break,
                            Ok(false) => {}
                            Ok(true) => {
                                let state = receiver.borrow_and_update().clone();
                                if previous.as_ref() != Some(&state) {
                                    let notice = history.update(
                                        state.as_ref(),
                                        chrono::Utc::now().timestamp_millis(),
                                    );
                                    ui.render(state.as_ref(), notice.as_ref());
                                    previous = Some(state);
                                }
                            }
                        }
                    } else if !ui.paused && Instant::now() >= ui.next {
                        ui.preview(ui.step + 1);
                    }
                    if !ui.registered && Instant::now() >= retry {
                        ui.register();
                        retry = Instant::now() + Duration::from_secs(5);
                    }
                    continue;
                }
                RELAY => {
                    let action = match msg.lParam as u32 {
                        WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => SHOW,
                        WM_RBUTTONUP | WM_CONTEXTMENU => ui.menu(),
                        _ => 0,
                    };
                    if !ui.action(action) {
                        break;
                    }
                    continue;
                }
                ACTION => {
                    if !ui.action(msg.wParam) {
                        break;
                    }
                    continue;
                }
                REBUILD => {
                    ui.register();
                    continue;
                }
                _ => {}
            }
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    interest.hwnd.store(null_mut(), Release);
    Ok(())
}
