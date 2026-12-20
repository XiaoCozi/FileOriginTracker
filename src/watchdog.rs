//! 看门狗（Watchdog）模块：让后台程序“固化”常驻，异常消失后自动恢复。
//!
//! 为什么需要它？
//! 主程序虽然已经做了很多防崩溃处理，但下面这些情况仍然会让进程直接消失，
//! 而且程序自己来不及做任何记录：
//! - 被安全软件（如 360）静默结束；
//! - 被任务管理器或其他程序强行终止；
//! - 原生代码（Win32 / SQLite / ETW）出现访问冲突，进程直接退出；
//! - 系统蓝屏、异常断电等。
//!
//! 解决思路是“看门狗”：
//! 1. 主程序启动成功后，额外启动一个同 exe 的看门狗子进程（命令行参数 `--watchdog`）。
//!    看门狗进程几乎不占 CPU：它只是阻塞等待主进程退出，内存也只有几 MB。
//! 2. 看门狗通过数据目录下的 `watchdog.pid` 找到当前主进程，并等待它结束。
//! 3. 如果主进程是被异常结束的（没有收到“正常退出”信号），看门狗会在 3 秒后
//!    重新启动主进程，于是托盘图标、ETW 监控都会自动恢复。
//! 4. 如果用户是主动点“退出”、或者系统正在关机，主程序会先发出“正常退出”信号，
//!    看门狗收到后也一起退出，不会把程序又拉起来。
//!
//! 另外还提供 `RunningMarker`：
//! 主程序启动时在数据目录写一个 `running.marker` 文件，正常退出时删除它。
//! 下次启动如果发现这个文件还在，就说明上次没有正常退出，会在日志里留下记录，
//! 方便事后排查“什么时候消失的”。

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, OpenProcess, SetEvent, SetPriorityClass,
    WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW, EVENT_MODIFY_STATE,
    IDLE_PRIORITY_CLASS, PROCESS_SYNCHRONIZE, SYNCHRONIZATION_ACCESS_RIGHTS,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};

use crate::util::wide;

/// 看门狗子进程使用的命令行参数。
pub const WATCHDOG_ARG: &str = "--watchdog";

/// 看门狗单例互斥体名称：保证同一登录会话只存在一个看门狗。
const WATCHDOG_MUTEX_NAME: &str = "Local\\FileOriginTracker.Watchdog";

/// 看门狗“正常退出”信号（命名事件）。
///
/// 主程序主动退出前把事件设为“已触发”，看门狗看到后就不再重新拉起主进程。
const WATCHDOG_STOP_EVENT_NAME: &str = "Local\\FileOriginTracker.WatchdogStop";

/// 记录当前主进程 PID 的文件（放在数据目录下）。
const MAIN_PID_FILE: &str = "watchdog.pid";

/// 看门狗自己的日志文件（和主程序日志分开，避免两个进程同时写一个文件）。
const WATCHDOG_LOG_FILE: &str = "watchdog.log";

/// 主程序运行标记文件：正常退出时会删除，异常退出时会残留。
const RUNNING_MARKER_FILE: &str = "running.marker";

/// 主进程异常退出后，等待多久再重新启动。
const RESTART_DELAY: Duration = Duration::from_secs(3);

/// 连续崩溃时的最大等待时间（指数退避上限）。
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// 主进程连续运行超过这个时间，就认为它已经稳定，重置退避时间。
const STABLE_RUN: Duration = Duration::from_secs(30);

/// OpenEventW / OpenProcess 等待对象需要的 SYNCHRONIZE 权限（0x00100000）。
///
/// windows crate 里的 `SYNCHRONIZE` 常量是文件权限类型，这里单独定义同步权限常量。
const SYNCHRONIZE_RIGHTS: SYNCHRONIZATION_ACCESS_RIGHTS = SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000);

/// 判断命令行参数是不是在看门狗模式下运行。
pub fn is_watchdog_invocation(arguments: &[String]) -> bool {
    arguments.get(1).map(String::as_str) == Some(WATCHDOG_ARG)
}

/// 主程序启动时调用：确保看门狗已经在运行。
///
/// 必须在主程序取得单实例锁、并确认是管理员进程之后调用，
/// 避免普通权限的临时进程（提权前/重复启动的进程）误写 PID 文件。
pub fn ensure_running() {
    // 1. 先把自己的 PID 写进文件，看门狗会通过它找到当前主进程。
    write_main_pid();

    // 2. 尝试创建看门狗互斥体，判断看门狗是否已经在运行。
    //
    //    CreateMutexW 即使互斥体已经存在也会返回一个有效句柄，
    //    只是 GetLastError() 会变成 ERROR_ALREADY_EXISTS。
    //    所以创建后要立刻读错误码，再关闭临时句柄。
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut stable_checks = 0;
    loop {
        let mutex_name = wide(WATCHDOG_MUTEX_NAME);
        let Ok(handle) = (unsafe { CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())) }) else {
            // 创建失败（极少见），本次放弃启动看门狗，不影响主程序运行。
            return;
        };
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        unsafe {
            let _ = CloseHandle(handle);
        }

        if !already_exists {
            // 看门狗不在运行，跳出循环去创建它。
            break;
        }

        // 看门狗互斥体存在，但可能正处于“收到正常退出信号、马上要退出”的状态
        // （例如用户点了“以管理员身份重新启动”）。这种情况下等它退出后再创建新的，
        // 否则新主进程会以为看门狗还在，结果旧的退出后就没有看门狗了。
        if watchdog_is_stopping() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }

        // 再隔一小段时间复查两次：排除“旧看门狗刚释放事件、还没来得及释放互斥体”
        // 的瞬间。连续两次都发现互斥体存在，才确认看门狗确实稳定运行。
        if stable_checks < 2 && Instant::now() < deadline {
            stable_checks += 1;
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        // 看门狗正在正常运行，不需要重复创建。
        return;
    }

    // 3. 启动看门狗子进程。
    //
    //    子进程继承主进程的管理员令牌，所以看门狗之后拉起的新主进程
    //    也是管理员权限，不会再弹 UAC 提权框。
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command.arg(WATCHDOG_ARG);
    // 不弹出控制台窗口（主程序是 GUI 程序，这里再加一道保险）。
    command.creation_flags(CREATE_NO_WINDOW.0);
    let _ = command.spawn();
}

/// 主程序正常退出前调用：通知看门狗一起退出，不要重新拉起主进程。
///
/// 重复调用是安全的（事件不存在或已经触发都不会出错）。
pub fn notify_normal_exit() {
    let event_name = wide(WATCHDOG_STOP_EVENT_NAME);
    unsafe {
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_name.as_ptr())) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }

    // 清掉 PID 文件和运行标记，避免下次启动读到过期的 PID 或误报“上次异常退出”。
    if let Some(directory) = data_dir() {
        let _ = std::fs::remove_file(directory.join(MAIN_PID_FILE));
        let _ = std::fs::remove_file(directory.join(RUNNING_MARKER_FILE));
    }
}

/// 看门狗进程入口（`程序.exe --watchdog`）。
///
/// 这是一个阻塞循环，直到收到“正常退出”信号、系统关机，或者启动失败才返回。
pub fn run_watchdog() {
    unsafe {
        // 看门狗只做等待，把优先级降到最低，尽量不跟其他程序抢 CPU。
        let _ = SetPriorityClass(
            windows::Win32::System::Threading::GetCurrentProcess(),
            IDLE_PRIORITY_CLASS,
        );
    }

    // 1. 创建单例互斥体：已经有看门狗在运行时直接退出，避免出现多个看门狗。
    let mutex_name = wide(WATCHDOG_MUTEX_NAME);
    let Ok(mutex) = (unsafe { CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())) }) else {
        return;
    };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        return;
    }

    // 2. 创建“正常退出”信号事件。
    //    第二个参数 true 表示手动重置事件：一旦触发就一直保持触发状态，直到对象销毁。
    let event_name = wide(WATCHDOG_STOP_EVENT_NAME);
    let stop_event = match unsafe {
        CreateEventW(None, true, false, PCWSTR(event_name.as_ptr()))
    } {
        Ok(handle) => handle,
        Err(_) => {
            unsafe {
                let _ = CloseHandle(mutex);
            }
            return;
        }
    };

    log_watchdog("看门狗已启动，开始守护主进程");

    // 连续异常退出时的等待时间，每次翻倍，上限 60 秒，防止崩溃循环疯狂重启。
    let mut backoff = RESTART_DELAY;

    loop {
        // 读取主进程 PID，并打开它的句柄。
        // 如果进程不存在或已经退出，wait_process_handle 会返回 None。
        let main_handle = read_main_pid().and_then(wait_process_handle);

        if let Some(handle) = main_handle {
            // 主进程正在运行：阻塞等待“主进程退出”或“正常退出信号”任意一个发生。
            // WaitForMultipleObjects 返回数组里第一个被触发对象的索引：
            //   0 → 主进程退出（异常情况，需要拉起）
            //   1 → 收到正常退出信号（用户主动退出/重启/关机）
            let started = Instant::now();
            let wait = unsafe { WaitForMultipleObjects(&[handle, stop_event], false, u32::MAX) };
            unsafe {
                let _ = CloseHandle(handle);
            }

            if wait.0 == WAIT_OBJECT_0.0 + 1 {
                // 收到正常退出信号：直接退出循环。
                break;
            }

            // 主进程已经退出。如果它稳定运行了足够久，就重置退避时间。
            if started.elapsed() >= STABLE_RUN {
                backoff = RESTART_DELAY;
            }
        }

        // 走到这里说明主进程已经退出（或者 PID 文件无效）。
        // 先确认是不是正常退出 / 系统关机，避免误拉起。
        if stop_signaled(stop_event) {
            break;
        }
        if system_shutting_down() {
            log_watchdog("系统正在关机，看门狗退出");
            break;
        }

        // 等待一小段时间再重启，同时继续监听正常退出信号。
        log_watchdog(&format!(
            "主进程已退出，{} 秒后检查是否需要重新启动",
            backoff.as_secs()
        ));
        if wait_with_stop(stop_event, backoff) {
            break;
        }
        if system_shutting_down() {
            break;
        }

        // 等待期间用户可能已经手动启动了主程序：
        // 如果 PID 文件指向的进程正在运行，就直接继续守护它，不重复启动。
        if let Some(pid) = read_main_pid() {
            if process_is_running(pid) {
                log_watchdog("检测到已有新的主进程在运行，继续守护");
                backoff = RESTART_DELAY;
                continue;
            }
        }

        // 拉起主进程。
        if restart_main_process() {
            log_watchdog("主进程异常退出，已重新启动");
        } else {
            log_watchdog("重新启动主进程失败，稍后重试");
        }

        // 给新主进程一点启动时间，再读它写下的新 PID；
        // 如果启动后又马上退出，下次等待时间会翻倍。
        if wait_with_stop(stop_event, Duration::from_secs(2)) {
            break;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }

    log_watchdog("看门狗已退出");
    unsafe {
        // 先释放互斥体，再关闭事件：新主进程启动时一旦发现互斥体已释放，
        // 就能立刻创建新的看门狗，不会卡在“看门狗正在退出”的中间状态。
        let _ = CloseHandle(mutex);
        let _ = CloseHandle(stop_event);
    }
}

/// 读取主程序写入的 PID 文件。
fn read_main_pid() -> Option<u32> {
    let path = data_dir()?.join(MAIN_PID_FILE);
    let text = std::fs::read_to_string(path).ok()?;
    let pid: u32 = text.trim().parse().ok()?;
    if pid == 0 {
        None
    } else {
        Some(pid)
    }
}

/// 把当前主进程 PID 写入数据目录。
fn write_main_pid() {
    let Some(directory) = data_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&directory);
    let _ = std::fs::write(
        directory.join(MAIN_PID_FILE),
        std::process::id().to_string(),
    );
}

/// 判断指定 PID 的进程是否仍在运行。
fn process_is_running(pid: u32) -> bool {
    wait_process_handle(pid).is_some()
}

/// 尝试打开指定 PID 的进程并检查它是否仍在运行。
///
/// 返回 `Some(句柄)` 表示进程正在运行，调用方负责关闭句柄；
/// 返回 `None` 表示进程已经退出或无法打开（例如权限不足）。
fn wait_process_handle(pid: u32) -> Option<HANDLE> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok()?;
    // 等 0 毫秒：立刻返回。
    //   WAIT_TIMEOUT  → 进程还在运行
    //   WAIT_OBJECT_0 → 进程已经退出
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    if wait == WAIT_TIMEOUT {
        Some(handle)
    } else {
        unsafe {
            let _ = CloseHandle(handle);
        }
        None
    }
}

/// 重新启动主程序（不带参数，继承看门狗的管理员权限）。
fn restart_main_process() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut command = std::process::Command::new(exe);
    command.creation_flags(CREATE_NO_WINDOW.0);
    command.spawn().is_ok()
}

/// “正常退出”事件是否已经触发。
fn stop_signaled(stop_event: HANDLE) -> bool {
    unsafe { WaitForSingleObject(stop_event, 0) == WAIT_OBJECT_0 }
}

/// 等待指定时长，期间如果收到“正常退出”信号就提前返回 true。
fn wait_with_stop(stop_event: HANDLE, duration: Duration) -> bool {
    let milliseconds = duration.as_millis().min(u32::MAX as u128) as u32;
    let wait = unsafe { WaitForSingleObject(stop_event, milliseconds) };
    wait == WAIT_OBJECT_0
}

/// 当前 Windows 是否正在关机/重启。
///
/// 关机时系统会逐个结束所有进程，如果看门狗这时把主程序拉起来，
/// 会拖慢关机或者造成重启后出现意外状态，所以关机时不再拉起。
fn system_shutting_down() -> bool {
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

/// 检查是否已经存在一个“正在退出”的看门狗。
///
/// 判断方式：打开“正常退出”事件，看它是否已经处于触发状态。
fn watchdog_is_stopping() -> bool {
    let event_name = wide(WATCHDOG_STOP_EVENT_NAME);
    unsafe {
        match OpenEventW(SYNCHRONIZE_RIGHTS, false, PCWSTR(event_name.as_ptr())) {
            Ok(event) => {
                let stopping = WaitForSingleObject(event, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(event);
                stopping
            }
            Err(_) => false,
        }
    }
}

/// 当前生效的数据目录（用于存放 PID 文件、日志和运行标记）。
///
/// 优先使用 `storage` 模块解析出的当前生效目录（支持用户在设置里自定义存储位置），
/// 失败时退回默认基准目录。
fn data_dir() -> Option<PathBuf> {
    crate::storage::active_data_dir()
        .or_else(|_| crate::config::Config::base_dir())
        .ok()
}

/// 写一行看门狗日志（追加到数据目录的 `watchdog.log`）。
fn log_watchdog(message: &str) {
    let Some(directory) = data_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&directory);
    let path = directory.join(WATCHDOG_LOG_FILE);

    // 防止日志无限增长：超过 512KB 就清空重来。
    if std::fs::metadata(&path)
        .map(|meta| meta.len() > 512 * 1024)
        .unwrap_or(false)
    {
        let _ = std::fs::write(&path, "");
    }

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let line = format!("{} {}\n", seconds, message);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = file.write_all(line.as_bytes());
    }
}

/// 运行标记：主程序启动时创建，正常退出时自动删除。
///
/// 如果下次启动时发现这个文件还在，就说明上一次主进程没有走正常退出流程
/// （崩溃、被安全软件结束、系统断电等），日志里会留下一条警告方便排查。
pub struct RunningMarker {
    path: PathBuf,
}

impl RunningMarker {
    /// 在数据目录创建运行标记，并检查上次是否异常退出。
    pub fn acquire(data_dir: &Path) -> Self {
        let path = data_dir.join(RUNNING_MARKER_FILE);
        if path.exists() {
            log::warn!(
                "检测到上次没有正常退出（可能是崩溃、被安全软件结束或系统异常断电），本次已自动恢复"
            );
        }
        let _ = std::fs::write(&path, std::process::id().to_string());
        Self { path }
    }
}

impl Drop for RunningMarker {
    /// 主程序正常结束（包括 main 返回、退出消息循环）时删除标记文件。
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
