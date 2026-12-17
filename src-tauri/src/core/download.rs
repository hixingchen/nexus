//! 用**系统自带的 curl** 下载文件（不引 HTTP 客户端）。
//!
//! **为什么是 curl 而不是 reqwest 之类**：Rust 侧至今没有 HTTP 依赖，而需要下载的东西
//! 只有三处——nvm 安装器（GitHub release 直链）、Node 版本索引（nvm 镜像上的 `index.json`）、
//! AI 私有运行时的 Node zip。前两处的地址前端也够不着（CSP 只放开了 api.github.com），
//! 引一个客户端只为下这三个文件不划算。Windows 10 1803 起自带 `curl.exe`。
//!
//! 本模块是从 `commands/node.rs` 提取的（PDF-1 规则三：run_curl 第 3 次被用到）。
//! 提取时行为**逐字保持不变**，包括 curl 的参数与错误文案——那几条是被事故打磨出来的。

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Windows 自带的 curl（Win10 1803 起内置）。
///
/// 用绝对路径而不是裸名：一是不依赖 PATH（Nexus 启动时的 PATH 未必和用户终端一样），
/// 二是不受 Windows "先搜当前目录"的影响。
pub fn system_curl() -> PathBuf {
    let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    Path::new(&sysroot).join("System32").join("curl.exe")
}

/// curl 调用的公共部分：拼参数、起进程、把非零退出码翻成带地址的错误。
/// `dest` 为 `None` = 不指定 `-o`，curl 把正文写到 stdout。
///
/// `curl` 路径由调用方给：生产传 `system_curl()`（Windows 自带 curl.exe）；测试注入
/// 假 curl 走同一段参数拼装/错误归类（审计：download.rs 此前 0 测试——成功/非零退出/
/// 错误文案/进度回调都只能等真联网才走到）。
fn curl_command_with(curl: &Path, url: &str, dest: Option<&Path>, max_time: u32) -> Result<Command, String> {
    if !curl.is_file() {
        return Err(format!(
            "找不到 {}（Windows 自带的下载组件）——请手动下载：{}",
            curl.display(),
            url
        ));
    }
    if let Some(dir) = dest.and_then(Path::parent) {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录 {} 失败: {}", dir.display(), e))?;
    }

    let mut cmd = Command::new(curl);
    // 显式设置收口（spawn_guard 的 GUARD-1）：这里是绝对路径调用，本来就不搜当前目录，
    // 写上是为了让"新增的进程调用"在守卫里是一次明确决定，而不是漏写
    cmd.env("NoDefaultCurrentDirectoryInExePath", "1").args([
        "-L",                 // release 直链会 302，镜像也会 302
        "--fail",             // 4xx/5xx 直接算失败，别把错误页当成正经文件存下来
        "--retry", "3",       // 国内直连偶尔断流，重试几次比让用户重来便宜
        "--retry-delay", "2",
        "--connect-timeout", "20",
        "--max-time",
    ]);
    cmd.arg(max_time.to_string())
        .args(["--silent", "--show-error"]);
    if let Some(d) = dest {
        cmd.arg("-o").arg(d);
    }
    cmd.arg(url);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

/// 运行 curl 并把结果原样返回（成功时 stdout/stderr 都在 `Output` 里）。
pub fn run_curl_raw(
    url: &str,
    dest: Option<&Path>,
    max_time: u32,
) -> Result<Output, String> {
    run_curl_raw_with(&system_curl(), url, dest, max_time)
}

fn run_curl_raw_with(
    curl: &Path,
    url: &str,
    dest: Option<&Path>,
    max_time: u32,
) -> Result<Output, String> {
    let out = curl_command_with(curl, url, dest, max_time)?
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("启动下载失败: {}", e))?;
    if !out.status.success() {
        let detail = crate::core::textenc::decode_to_string(&out.stderr);
        return Err(format!(
            "下载失败（curl 退出码 {:?}）：{}\n地址：{}",
            out.status.code(),
            detail.trim(),
            url
        ));
    }
    Ok(out)
}

/// 把一个 URL 下到本地文件（`max_time` 是整体超时，单位秒）。
///
/// 失败时把 URL 一起写进错误里：这几条地址有的来自常量、有的来自用户的 `settings.txt`，
/// 出问题时第一件要知道的事就是"到底去哪个地址取的"。
pub fn run_curl(url: &str, dest: &Path, max_time: u32) -> Result<(), String> {
    run_curl_raw(url, Some(dest), max_time).map(|_| ())
}

/// 同上，但结果**直接从 stdout 取**，不落任何文件（CQ-43）。
///
/// 为什么要有这一支：Node 版本索引原先下到固定的 `%TEMP%\nexus\node-index.json` 再读回来，
/// 而两条并发调用（关掉面板再打开就会触发）会同时写它——curl 截断重写时另一路读到半截，
/// 报出来是"版本索引不是预期的 JSON"这种假错误。索引本来就只是一次性解析，不必落盘。
pub fn run_curl_stdout(url: &str, max_time: u32) -> Result<Vec<u8>, String> {
    run_curl_raw(url, None, max_time).map(|out| out.stdout)
}

/// 下载到文件，过程中回调**已落盘的字节数**（用来给界面报进度）。
///
/// 为什么要边下边报：AI 私有运行时首次要下 36MB 的 Node + 269MB 的 dsh，而**没有进度的
/// 转圈和"卡死"是分不出来的**——用户这次整场困惑的底色就是"不知道它在干嘛"。curl 的
/// `--progress-bar` 写在 stderr 上、格式不稳定，不如直接轮询目标文件大小：它天然反映
/// "已经存下来多少"，重定向、断点、镜像 302 都不影响这个口径。
///
/// 轮询间隔 300ms：对肉眼足够连续，又不会为了几个字节把 CPU 烧起来。
pub fn download_with_progress(
    url: &str,
    dest: &Path,
    max_time: u32,
    on_progress: &dyn Fn(u64),
) -> Result<(), String> {
    download_with_progress_with(&system_curl(), url, dest, max_time, on_progress)
}

fn download_with_progress_with(
    curl: &Path,
    url: &str,
    dest: &Path,
    max_time: u32,
    on_progress: &dyn Fn(u64),
) -> Result<(), String> {
    let mut child = curl_command_with(curl, url, Some(dest), max_time)?
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // stderr 必须收走：curl 出错时把原因写在这里，而它正是我们要回给界面的"原话"
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动下载失败: {}", e))?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(max_time as u64 + 30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                on_progress(std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0));
                if std::time::Instant::now() >= deadline {
                    // curl 自己也有 --max-time 兜底，这里只是防"它没退干净"
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("下载超时（超过 {} 秒）：{}", max_time, url));
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            Err(e) => return Err(format!("等待下载结束失败: {}", e)),
        }
    };

    let mut detail = String::new();
    if let Some(mut err) = child.stderr.take() {
        use std::io::Read;
        let _ = err.read_to_string(&mut detail);
    }
    if !status.success() {
        return Err(format!(
            "下载失败（curl 退出码 {:?}）：{}\n地址：{}",
            status.code(),
            detail.trim(),
            url
        ));
    }
    // 收尾再报一次：最后一次轮询可能停在"还差最后几 MB"的那一刻
    on_progress(std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// 临时目录里的假 curl（.cmd）：URL 以 `fail` 结尾 → 退出码 22 + stderr；
    /// `sleep` → 停留几秒；其它 → 把 "hello-from-fake" 写到 `-o` 或 stdout，并记录 argv。
    /// 审计：download.rs 原先 0 测试；成功/非零退出/错误文案/进度回调/参数拼装从没被跑过。
    #[cfg(windows)]
    fn fake_curl() -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "nexus-fake-curl-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-curl.cmd");
        let body = r#"@echo off
setlocal enabledelayedexpansion
rem shift also moves %0: save script dir first (otherwise %~dp0 becomes last arg path)
set "HERE=%~dp0"
set "OUT="
set "LAST="
:loop
if "%~1"=="" goto done
if not "%~1"=="-o" goto noto
shift
set "OUT=%~1"
:noto
set "LAST=%~1"
shift
goto loop
:done
echo %* > "%HERE%argv.txt"
if "%LAST:~-4%"=="fail" goto fail
if "%LAST%"=="sleep" goto sleep
if defined OUT (
  echo hello-from-fake> "!OUT!"
) else (
  echo hello-from-fake
)
exit /b 0
:fail
echo curl: (22) The requested URL returned error: 404 1>&2
exit /b 22
:sleep
ping -n 4 127.0.0.1 >nul
exit /b 0
"#;
        std::fs::write(&script, body).unwrap();
        (dir, script)
    }

    #[test]
    fn test_missing_curl_reports_path() {
        let p = std::env::temp_dir().join("nexus-no-such-curl-xyz.exe");
        let err = curl_command_with(&p, "http://example.test", None, 1).unwrap_err();
        assert!(err.contains("找不到"), "缺 curl 时要说清楚路径: {err}");
        assert!(err.contains("http://example.test"), "错误里要带下载地址: {err}");
    }

    #[test]
    #[cfg(windows)]
    fn test_curl_command_builds_expected_args_and_returns_stdout() {
        let (dir, script) = fake_curl();
        let out = run_curl_raw_with(&script, "http://example.test/ok", None, 42).expect("假 curl 应成功");
        let stdout = crate::core::textenc::decode_to_string(&out.stdout);
        assert!(stdout.contains("hello-from-fake"), "stdout: {stdout}");
        let argv = std::fs::read_to_string(dir.join("argv.txt")).unwrap();
        for expect in [
            "-L", "--fail", "--retry 3", "--retry-delay 2", "--connect-timeout 20",
            "--max-time 42", "--silent", "--show-error", "http://example.test/ok",
        ] {
            assert!(argv.contains(expect), "argv 里缺 {expect}: {argv}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(windows)]
    fn test_run_curl_raw_reports_exit_code_stderr_and_url() {
        let (dir, script) = fake_curl();
        let err = run_curl_raw_with(&script, "http://example.test/fail", None, 5).unwrap_err();
        assert!(err.contains("curl 退出码 Some(22)"), "{err}");
        assert!(err.contains("404"), "stderr 原文应带回来: {err}");
        assert!(err.contains("http://example.test/fail"), "错误里要写清地址: {err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(windows)]
    fn test_download_with_progress_writes_file_and_reports_progress() {
        let (dir, script) = fake_curl();
        let dest = dir.join("nested").join("out.bin");
        let seen = std::sync::Mutex::new(Vec::new());
        download_with_progress_with(&script, "http://example.test/ok", &dest, 10, &|n| {
            seen.lock().unwrap().push(n)
        })
        .expect("假 curl 应成功");
        let text = std::fs::read_to_string(&dest).unwrap();
        assert!(text.contains("hello-from-fake"), "文件应有内容: {text}");
        assert!(
            seen.lock().unwrap().iter().any(|&n| n > 0),
            "进度回调应至少报过一次正字节数: {:?}",
            *seen.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(windows)]
    fn test_download_with_progress_reports_failure() {
        let (dir, script) = fake_curl();
        let dest = dir.join("out.bin");
        let err = download_with_progress_with(&script, "http://example.test/fail", &dest, 10, &|_| {})
            .unwrap_err();
        assert!(err.contains("curl 退出码 Some(22)"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
