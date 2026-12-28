//! 一键登录台服 Lost Ark（MangoT5）启动器。启动器的登录界面是内嵌 IE 控件里的网页：账号密码在 loginIFrame，
//! 登录后弹出 OTP 页 otpFrame，过了 OTP 再点开始游戏。这里直接读写网页 DOM 填表、点页面自己的按钮，不模拟键盘，不受焦点、输入法影响。
//! 在后台线程跑，结果用 WM_APP_LOGIN 发回磁贴（lparam 是 Box<Result<String, String>>，两边都是给用户看的提示）。

use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use authcore::Otp;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::System::Ole::DISPID_PROPERTYPUT;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Variant::*;
use windows::Win32::UI::Accessibility::ObjectFromLresult;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

use crate::WM_APP_LOGIN;
use crate::config::tr;

/// 台服安装包（Inno Setup）的卸载项，InstallLocation 是安装目录
const UNINSTALL_KEY: PCWSTR = w!("SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{5FC52390-E484-46EC-8256-138A38686927}_is1");
const IID_IHTMLDOCUMENT2: GUID = GUID::from_u128(0x332c4425_26cb_11d0_b483_00c04fd90119);

/// 用完自动 VariantClear 的 VARIANT；和 VARIANT 同布局，可以直接当参数数组传
#[repr(transparent)]
struct Var(VARIANT);

impl Drop for Var {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

impl Var {
    fn str(s: &str) -> Var {
        let mut v = VARIANT::default();
        unsafe {
            let v0 = &mut *v.Anonymous.Anonymous;
            v0.vt = VT_BSTR;
            v0.Anonymous.bstrVal = ManuallyDrop::new(BSTR::from(s));
        }
        Var(v)
    }

    fn vt(&self) -> VARENUM {
        unsafe { self.0.Anonymous.Anonymous.vt }
    }
}

/// 网页里的一个对象（IE 的 IDispatch）：按名字取属性、改属性、调方法，相当于 JS 里的 a.b、a.b = s、a.b(s)
struct Js(IDispatch);

impl Js {
    fn invoke(&self, name: &str, flags: DISPATCH_FLAGS, arg: Option<&str>) -> Option<Var> {
        let n = HSTRING::from(name);
        let mut id = 0;
        let mut args: Vec<Var> = arg.map(Var::str).into_iter().collect();
        let mut put = DISPID_PROPERTYPUT;
        let is_put = flags == DISPATCH_PROPERTYPUT;
        let params = DISPPARAMS { rgvarg: args.as_mut_ptr().cast(), rgdispidNamedArgs: if is_put { &mut put } else { std::ptr::null_mut() }, cArgs: args.len() as u32, cNamedArgs: is_put as u32 };
        let mut out = Var(VARIANT::default());
        unsafe {
            self.0.GetIDsOfNames(&GUID::zeroed(), &PCWSTR(n.as_ptr()), 1, 0, &mut id).ok()?;
            self.0.Invoke(id, &GUID::zeroed(), 0, flags, &params, Some(&mut out.0), None, None).ok()?;
        }
        Some(out)
    }

    fn obj(v: Var) -> Option<Js> {
        (v.vt() == VT_DISPATCH).then(|| unsafe { (*v.0.Anonymous.Anonymous.Anonymous.pdispVal).clone() }).flatten().map(Js)
    }

    /// a.name，是对象时
    fn get(&self, name: &str) -> Option<Js> {
        Js::obj(self.invoke(name, DISPATCH_PROPERTYGET, None)?)
    }

    /// a.name，是字符串时；别的类型当空串
    fn text(&self, name: &str) -> String {
        self.string(name).unwrap_or_default()
    }

    fn string(&self, name: &str) -> Option<String> {
        self.invoke(name, DISPATCH_PROPERTYGET, None).filter(|v| v.vt() == VT_BSTR).map(|v| unsafe { v.0.Anonymous.Anonymous.Anonymous.bstrVal.to_string() })
    }

    fn flag(&self, name: &str) -> Option<bool> {
        let v = self.invoke(name, DISPATCH_PROPERTYGET, None)?;
        (v.vt() == VT_BOOL).then(|| unsafe { v.0.Anonymous.Anonymous.Anonymous.boolVal.as_bool() })
    }

    fn set(&self, name: &str, s: &str) -> bool {
        self.invoke(name, DISPATCH_PROPERTYPUT, Some(s)).is_some()
    }

    /// 点一下按钮，触发页面自己的 onclick
    fn click(&self) -> bool {
        self.invoke("click", DISPATCH_METHOD, None).is_some()
    }

    /// document.getElementById(id)
    fn el(&self, id: &str) -> Option<Js> {
        Js::obj(self.invoke("getElementById", DISPATCH_METHOD, Some(id))?)
    }

    /// document.querySelector(sel)
    fn one(&self, sel: &str) -> Option<Js> {
        Js::obj(self.invoke("querySelector", DISPATCH_METHOD, Some(sel))?)
    }

    /// 读最终样式，同时覆盖样式表、class 和页面脚本设置的显示状态。
    fn visible(&self) -> Option<bool> {
        let style = self.get("currentStyle")?;
        Some(style.string("display")? != "none" && style.string("visibility")? != "hidden")
    }

    fn shown(&self, sel: &str) -> Option<bool> {
        // 页面正在切换或读取失败时，不能当作验证码已经通过。
        self.one(sel)?.visible()
    }

    // 版本检查结束时才有明确结果，单凭登录页暂时消失不能判定已登录。
    fn game_state(&self) -> Option<String> {
        if self.shown(".btn-maintain") == Some(true) {
            return Some("MAINTAIN".into());
        }
        let button = self.el("playButton")?;
        if !button.visible()? {
            return None;
        }
        let state = button.text("innerText");
        matches!(state.as_str(), "PLAY" | "UPDATE" | "REPAIR" | "ERROR").then_some(state)
    }

    /// 提交后可能先收起密码表单，过一会儿才弹出验证码页。切换中继续等。
    fn needs_otp(&self) -> Option<std::result::Result<bool, String>> {
        if self.shown("#otpScreen")? {
            return Some(Ok(true));
        }
        if !self.shown("#loginScreen")? {
            return self.game_state().map(|_| Ok(false));
        }
        let err = self.frame("loginIFrame")?.msg("errorMsg");
        (!err.is_empty()).then_some(Err(err))
    }

    /// 页面里的提示文字，去掉开头的“*”
    fn msg(&self, id: &str) -> String {
        self.el(id).filter(|e| e.visible() == Some(true)).map(|e| e.text("innerText")).unwrap_or_default()
            .trim().trim_start_matches('*').trim().to_string()
    }

    /// 加载完的 iframe 的 document。用 contentDocument：从外部进程取 https 页面的 contentWindow.document 得到 null
    fn frame(&self, id: &str) -> Option<Js> {
        let doc = self.el(id)?.get("contentDocument")?;
        (doc.text("readyState") == "complete").then_some(doc)
    }
}

fn process_id(h: HWND) -> u32 {
    let mut id = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut id)) };
    id
}

fn matches_exe(pid: u32, exe: &Path) -> bool {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let result = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len);
        let _ = CloseHandle(handle);
        result.is_ok() && String::from_utf16_lossy(&path[..len as usize]).eq_ignore_ascii_case(&exe.to_string_lossy())
    }
}

// 启动器可能还没有窗口，不能根据网页是否出现来判断是否需要启动。
fn running(exe: &Path) -> windows::core::Result<bool> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut next = Process32FirstW(snapshot, &mut entry);
        while next.is_ok() {
            let name = PCWSTR(entry.szExeFile.as_ptr()).to_string().unwrap_or_default();
            if name.eq_ignore_ascii_case("Launcher.exe") && matches_exe(entry.th32ProcessID, exe) {
                break;
            }
            next = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
        match next {
            Ok(()) => Ok(true),
            Err(e) if e.code() == HRESULT::from_win32(ERROR_NO_MORE_FILES.0) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

unsafe extern "system" fn each_top(h: HWND, lp: LPARAM) -> BOOL {
    unsafe {
        let _ = EnumChildWindows(Some(h), Some(each_child), lp);
    }
    TRUE
}

unsafe extern "system" fn each_child(h: HWND, lp: LPARAM) -> BOOL {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    if String::from_utf16_lossy(&buf[..n]) == "Internet Explorer_Server" {
        unsafe { (*(lp.0 as *mut Vec<HWND>)).push(h) };
    }
    TRUE
}

/// 只访问安装目录中启动器自己的 IE 窗口，不能靠同名网页元素认出启动器。
fn find(exe: &Path) -> Option<(HWND, Js)> {
    let mut ies: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each_top), LPARAM(&mut ies as *mut _ as isize));
        let msg = RegisterWindowMessageW(w!("WM_HTML_GETOBJECT"));
        ies.into_iter().find_map(|h| {
            let top = GetAncestor(h, GA_ROOT);
            let pid = process_id(top);
            if process_id(h) != pid || !matches_exe(pid, exe) {
                return None;
            }
            let mut res = 0usize;
            if SendMessageTimeoutW(h, msg, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, Some(&mut res)).0 == 0 {
                return None;
            }
            let mut p = std::ptr::null_mut();
            ObjectFromLresult(LRESULT(res as isize), &IID_IHTMLDOCUMENT2, WPARAM(0), &mut p).ok()?;
            // IHTMLDocument2 派生自 IDispatch，按 IDispatch 用
            let doc = Js(IDispatch::from_raw(p));
            doc.el("loginIFrame").is_some().then_some((top, doc))
        })
    }
}

fn launcher_exe() -> Option<PathBuf> {
    let mut buf = [0u16; 520];
    let mut n = size_of_val(&buf) as u32;
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, w!("InstallLocation"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut n)) };
    if r != ERROR_SUCCESS || n < 4 || n as usize > size_of_val(&buf) {
        return None;
    }
    let dir = String::from_utf16(&buf[..n as usize / 2 - 1]).ok()?;
    let exe = PathBuf::from(dir).join("Launcher.exe");
    (exe.is_absolute() && exe.is_file()).then_some(exe)
}

/// 每 0.3 秒试一次 f，最多等 secs 秒
fn wait<T>(secs: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// 第一次填完先返回等待。下一轮从当前 iframe 重新取控件，内容仍匹配才交出提交按钮。
fn fill_login(form: &Js, user: &str, pass: &str) -> Option<Js> {
    let account = form.el("userID")?;
    let password = form.el("userPW")?;
    let submit = form.one(".btn-submit")?;
    if !password.string("type")?.eq_ignore_ascii_case("password") || password.flag("disabled")? || password.flag("readOnly")? {
        return None;
    }
    if account.string("value")? != user {
        if !account.flag("disabled")? && !account.flag("readOnly")? {
            account.set("value", user);
        }
        return None;
    }
    if password.string("value")? != pass {
        password.set("value", pass);
        return None;
    }
    (submit.flag("disabled") != Some(true)).then_some(submit)
}

fn fill_otp(od: &Js, code: &str) -> Option<Js> {
    let lock = od.el("lock")?;
    let cells: Vec<_> = (1..=code.len()).map(|i| od.el(&format!("otp{i}"))).collect::<Option<_>>()?;
    if od.el(&format!("otp{}", code.len() + 1)).is_some() {
        return None;
    }
    for (cell, digit) in cells.iter().zip(code.chars()) {
        if cell.flag("disabled")? || cell.flag("readOnly")? {
            return None;
        }
        let value = digit.to_string();
        if cell.string("value")? != value && !cell.set("value", &value) {
            return None;
        }
    }
    for (i, digit) in code.chars().enumerate() {
        if od.el(&format!("otp{}", i + 1))?.string("value")? != digit.to_string() {
            return None;
        }
    }
    (lock.flag("disabled") != Some(true)).then_some(lock)
}

fn run(user: &str, pass: &str, otp: &Otp) -> std::result::Result<String, String> {
    let late = || tr("启动器没有响应，请重试", "啟動器沒有回應，請重試", "The launcher didn't respond; try again").to_string();
    let exe = launcher_exe().ok_or(tr("找不到 Lost Ark 启动器", "找不到 Lost Ark 啟動器", "Lost Ark launcher not found"))?;
    if !running(&exe).map_err(|_| late())? {
        std::process::Command::new(&exe).current_dir(exe.parent().unwrap_or(&exe)).spawn().map_err(|_| tr("打不开 Lost Ark 启动器", "無法開啟 Lost Ark 啟動器", "Can't start the Lost Ark launcher"))?;
    }
    let (top, doc) = wait(60, || find(&exe)).ok_or_else(late)?;
    sign_in(&doc, user, pass, otp)?;
    start_game(top, &doc)
}

fn sign_in(doc: &Js, user: &str, pass: &str, otp: &Otp) -> std::result::Result<(), String> {
    let late = || tr("启动器没有响应，请重试", "啟動器沒有回應，請重試", "The launcher didn't respond; try again").to_string();
    let changed = || tr("启动器的登录页变了，没法自动填", "啟動器的登入頁變了，無法自動填入", "The launcher's sign-in page changed; can't fill it").to_string();
    if otp.period < 3 {
        return Err(tr("验证码周期太短，无法自动登录", "驗證碼週期太短，無法自動登入", "Code period too short for automatic sign-in.").into());
    }
    let submit = wait(30, || {
        let otp_visible = doc.shown("#otpScreen")?;
        let login_visible = doc.shown("#loginScreen")?;
        if otp_visible || (!login_visible && doc.game_state().is_some()) {
            return Some(Err(tr("启动器已登录，请先退出", "啟動器已登入，請先登出", "The launcher is already signed in; sign out first")));
        }
        if !login_visible {
            return None;
        }
        let form = doc.frame("loginIFrame")?;
        Some(Ok(fill_login(&form, user, pass)?))
    }).ok_or_else(|| tr("未能填好账号和密码，未提交", "未能填好帳號和密碼，未提交", "Could not fill the login form. Nothing submitted."))??;
    // 只重试填写，不重复点击登入或验证码确认。
    if !submit.click() {
        return Err(changed());
    }
    let needs_otp = wait(15, || doc.needs_otp()).ok_or_else(late)??;
    if !needs_otp {
        return Ok(());
    }
    let lock = wait(15, || {
        let time = now();
        if otp.remaining(time) < 3 || !doc.shown("#otpScreen")? {
            return None;
        }
        let od = doc.frame("otpFrame")?;
        let button = fill_otp(&od, &otp.code(time))?;
        let end = now();
        (otp.remaining(end) >= 3 && time / otp.period == end / otp.period).then_some(button)
    }).ok_or_else(|| tr("未能填好验证码，未提交", "未能填好驗證碼，未提交", "Could not fill the code. Code not submitted."))?;
    if !lock.click() {
        return Err(changed());
    }
    wait(15, || {
        if !doc.shown("#otpScreen")? && !doc.shown("#loginScreen")? {
            return Some(Ok(()));
        }
        let err = doc.frame("otpFrame")?.msg("errorMsgOtp");
        (!err.is_empty()).then_some(Err(err))
    }).ok_or_else(late)?
}

fn start_game(top: HWND, doc: &Js) -> std::result::Result<String, String> {
    let changed = || tr("启动器的登录页变了，没法自动填", "啟動器的登入頁變了，無法自動填入", "The launcher's sign-in page changed; can't fill it").to_string();
    // 登录后启动器检查游戏版本：开始按钮先是 WAIT，查完变成 PLAY / UPDATE / REPAIR / ERROR；维护时换成“維護中”按钮
    let state = wait(60, || {
        if doc.shown("#otpScreen")? || doc.shown("#loginScreen")? {
            return None;
        }
        doc.game_state()
    });
    let play = || doc.el("playButton").is_some_and(|btn| btn.click());
    let r = match state.as_deref() {
        Some("PLAY") if play() => Ok(tr("已登录，正在启动游戏", "已登入，正在啟動遊戲", "Signed in; starting the game").into()),
        // 先勾上启动器自带的“自動開啟遊戲”再点更新，更新完启动器自己开游戏
        Some("UPDATE") if (doc.one("#autoStart:checked").is_some() || doc.el("autoStart").is_some_and(|c| c.click())) && play() => {
            Ok(tr("正在更新游戏，更新完自动开始", "正在更新遊戲，更新完自動開始", "Updating the game; it starts when done").into())
        }
        Some("PLAY" | "UPDATE") => Err(changed()),
        Some("REPAIR") => Err(tr("游戏文件要修复，请在启动器里处理", "遊戲檔案需要修復，請在啟動器裡處理", "The game files need repair; fix them in the launcher").into()),
        Some("ERROR") => Err(tr("启动器检查版本出错，请看启动器里的提示", "啟動器檢查版本出錯，請看啟動器裡的提示", "The launcher's version check failed; see the launcher").into()),
        Some(_) => Err(tr("服务器维护中", "伺服器維護中", "The servers are under maintenance").into()),
        None => Err(tr("启动器还在检查版本，请稍后在启动器里开始游戏", "啟動器還在檢查版本，請稍後在啟動器裡開始遊戲", "The launcher is still checking the game version; start the game there").into()),
    };
    // 把启动器拿到前面：看启动和更新进度，或处理上面的提示
    unsafe {
        if IsIconic(top).as_bool() {
            let _ = ShowWindow(top, SW_RESTORE);
        }
        let _ = SetForegroundWindow(top);
    }
    r
}

/// 后台登录，完成后给 hwnd 发 WM_APP_LOGIN
pub fn start(hwnd: HWND, user: String, pass: String, otp: Otp) {
    let hw = hwnd.0 as usize;
    std::thread::spawn(move || {
        let r = match unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok() {
            Ok(()) => {
                let r = run(&user, &pass, &otp);
                unsafe { CoUninitialize() };
                r
            }
            Err(e) => Err(e.message()),
        };
        unsafe {
            let p = Box::into_raw(Box::new(r));
            if PostMessageW(Some(HWND(hw as _)), WM_APP_LOGIN, WPARAM(0), LPARAM(p as isize)).is_err() {
                drop(Box::from_raw(p));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Apartment;

    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    fn apartment() -> Apartment {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap() };
        Apartment
    }

    // 用内存里的 IE 文档跑同一套 COM 调用。没有外部地址、真实账号或游戏按钮。
    fn page(body: &str) -> Js {
        unsafe {
            const HTML: GUID = GUID::from_u128(0x25336920_03f9_11cf_8fd0_00aa00686f13);
            let doc: IPersistStreamInit = CoCreateInstance(&HTML, None, CLSCTX_INPROC_SERVER).unwrap();
            let html = format!("<!doctype html><meta http-equiv='X-UA-Compatible' content='IE=edge'><body>{body}</body>");
            let stream = windows::Win32::UI::Shell::SHCreateMemStream(Some(html.as_bytes())).unwrap();
            doc.Load(&stream).unwrap();
            let page = Js(doc.cast().unwrap());
            let mut msg = MSG::default();
            let until = Instant::now() + Duration::from_secs(3);
            while page.text("readyState") != "complete" {
                assert!(Instant::now() < until, "test page not ready");
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            page
        }
    }

    #[test]
    fn login_form() {
        let _com = apartment();
        {
            let form = page("<input id=userID><input type=password id=userPW><button class=btn-submit></button>");
            assert!(fill_login(&form, "sample", " test ").is_none());
            assert!(fill_login(&form, "sample", " test ").is_none());
            assert!(form.el("userPW").unwrap().set("value", ""));
            assert!(fill_login(&form, "sample", " test ").is_none());
            assert!(fill_login(&form, "sample", " test ").is_some());
            assert!(form.el("userPW").unwrap().text("value") == " test ");
            let blocked = page("<input id=userID value=sample><input type=password id=userPW value=test disabled><button class=btn-submit></button>");
            assert!(fill_login(&blocked, "sample", "test").is_none());
        }
    }

    #[test]
    fn incomplete_otp() {
        let _com = apartment();
        {
            let od = page("<input id=otp1><input id=otp3><button id=lock></button>");
            assert!(od.el("lock").is_some());
            assert!(fill_otp(&od, "123456").is_none());
        }
        let cells: String = (1..=6).map(|i| format!("<input id=otp{i}>")).collect();
        let od = page(&format!("{cells}<button id=lock></button>"));
        assert!(fill_otp(&od, "012345").is_some());
        assert_eq!(od.el("otp1").unwrap().text("value"), "0");
        assert!(fill_otp(&od, "01234567").is_none());
        assert!(fill_otp(&od, "1234").is_none());
    }

    #[test]
    fn login_states() {
        let _com = apartment();
        let otp = Otp { secret: vec![1; 20], algo: authcore::Algo::Sha1, digits: 6, period: 30 };
        let doc = page("<div id=loginScreen style='display:none'></div><div id=otpScreen></div>");
        assert!(doc.shown("#other").is_none());
        assert_eq!(doc.shown("#loginScreen"), Some(false));
        assert_eq!(doc.shown("#otpScreen"), Some(true));
        assert!(sign_in(&doc, "sample", "test", &otp).is_err());
        let doc = page("<div id=loginScreen style='display:none'></div><div id=otpScreen style='display:none'></div><button id=playButton>PLAY</button>");
        assert!(sign_in(&doc, "sample", "test", &otp).is_err());
        let short = Otp { period: 2, ..otp };
        assert!(sign_in(&doc, "sample", "test", &short).is_err());
    }

    #[test]
    fn hidden_login_sections_and_error_text() {
        let _com = apartment();
        let doc = page("<style>.hidden {display:none}</style><div id=loginScreen></div><div id=otpScreen class=hidden></div><span class=hidden id=errorMsg>previous attempt</span>");
        assert_eq!(doc.shown("#otpScreen"), Some(false));
        assert_eq!(doc.shown("#loginScreen"), Some(true));
        assert!(doc.msg("errorMsg").is_empty());
    }

    #[test]
    fn password_must_not_go_into_plain_text_field() {
        let _com = apartment();
        let form = page("<input id=userID value=sample><input id=userPW type=text><button class=btn-submit></button>");
        assert!(fill_login(&form, "sample", "test").is_none());
        assert!(form.el("userPW").unwrap().text("value").is_empty());
    }

    #[test]
    fn delayed_otp_does_not_skip_to_game() {
        let _com = apartment();
        let doc = page("<div id=loginScreen style='display:none'></div><div id=otpScreen style='display:none'></div><button id=playButton style='display:none'>PLAY</button>");
        assert_eq!(doc.needs_otp(), None);
        assert!(doc.el("otpScreen").unwrap().get("style").unwrap().set("display", "block"));
        assert_eq!(doc.needs_otp(), Some(Ok(true)));
    }

    #[test]
    fn login_error_does_not_resubmit() {
        let _com = apartment();
        let doc = page("<div id=loginScreen><iframe id=loginIFrame></iframe></div><div id=otpScreen style='display:none'></div>");
        let form = doc.frame("loginIFrame").unwrap();
        assert!(form.get("body").unwrap().set("innerHTML", r#"<input id=userID><input id=userPW type=password>
            <span id=errorMsg></span><button class=btn-submit onclick="document.getElementById('errorMsg').innerText+='* denied'"></button>"#));
        let otp = Otp { secret: vec![1; 20], algo: authcore::Algo::Sha1, digits: 6, period: 30 };
        let error = sign_in(&doc, "sample", "test", &otp).unwrap_err();
        assert_eq!(error, "denied");
    }

    #[test]
    fn slow_login_page() {
        let _com = apartment();
        let doc = page("<div id=loginScreen><iframe id=loginIFrame></iframe></div><div id=otpScreen style='display:none'><iframe id=otpFrame></iframe></div>");
        let form = doc.frame("loginIFrame").unwrap();
        assert!(fill_login(&form, "sample", "test").is_none());
        let body = form.get("body").unwrap();
        assert!(body.set("innerHTML", r#"<input id=userID><input id=userPW type=password>
            <button class=btn-submit onclick="parent.document.getElementById('loginScreen').style.display='none';parent.document.getElementById('otpScreen').style.display='block'"></button>"#));
        assert!(fill_login(&form, "sample", "test").is_none());
        assert!(fill_login(&form, "sample", "test").is_none());
        let od = doc.frame("otpFrame").unwrap();
        let cells: String = (1..=6).map(|i| format!("<input id=otp{i}>")).collect();
        assert!(od.get("body").unwrap().set("innerHTML", &format!(r#"{cells}
            <button id=lock onclick="parent.document.getElementById('otpScreen').style.display='none'"></button>"#)));
        let otp = Otp { secret: vec![1; 20], algo: authcore::Algo::Sha1, digits: 6, period: 30 };
        sign_in(&doc, "sample", "test", &otp).unwrap();
        assert_eq!(doc.shown("#otpScreen"), Some(false));
        assert_eq!(od.el("otp6").unwrap().text("value").len(), 1);
    }

    #[test]
    fn launcher_path() {
        let exe = std::env::current_exe().unwrap();
        assert!(matches_exe(std::process::id(), &exe));
        assert!(!matches_exe(std::process::id(), &exe.with_file_name("Launcher.exe")));
        assert!(!running(&exe).unwrap());
    }
}
