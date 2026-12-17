//! 项目批量启动的取消代际控制（AppState 持有的状态类型，原在 commands/process/project_start.rs）。
//! 移到 core 后 AppState 不再依赖 commands 层的类型；实现纯内存、无 Tauri 依赖。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// 项目批量启动的取消控制。
///
/// 背景：「全部启动」按序等待就绪可能持续数分钟（jp-console 这类上限 240 秒）。
/// 没有它时，一旦开始就无法中断——界面只能把「全部停止」禁用掉；即使调用停止，
/// 正在跑的启动循环也会把后面的服务继续拉起。
///
/// 语义：
/// - `begin`：每次批量启动领一个代次；同项目的旧代次从此视为已取消（防并发启动叠加）。
/// - `cancel`：标记**当前**代次取消（停止项目时先调它，再停进程）。
/// - `if_active`：把「本代次仍有效」的判定与 spawn 放在同一把锁里，
///   保证"停止之后不会再起新服务"没有竞态窗口。
/// - `finish`：只在当前记录仍属本代次时清理（不能误删被新启动取代后的记录）。
#[derive(Default)]
pub struct ProjectStartControl {
    next_run: AtomicU64,
    active: Mutex<HashMap<String, StartRun>>,
}

struct StartRun {
    run: u64,
    cancelled: bool,
}

impl ProjectStartControl {
    pub fn begin(&self, project_id: &str) -> u64 {
        let run = self.next_run.fetch_add(1, Ordering::Relaxed) + 1;
        self.lock_guard().insert(project_id.to_string(), StartRun { run, cancelled: false });
        run
    }

    pub fn cancel(&self, project_id: &str) {
        if let Some(state) = self.lock_guard().get_mut(project_id) {
            state.cancelled = true;
        }
    }

    pub fn can_continue(&self, project_id: &str, run: u64) -> bool {
        matches!(
            self.lock_guard().get(project_id),
            Some(s) if s.run == run && !s.cancelled
        )
    }

    /// 仅当本代次仍有效时执行 `f`；判定与执行在同一把锁内（见结构体说明）。
    pub fn if_active<T>(&self, project_id: &str, run: u64, f: impl FnOnce() -> T) -> Option<T> {
        let map = self.lock_guard();
        match map.get(project_id) {
            Some(s) if s.run == run && !s.cancelled => Some(f()),
            _ => None,
        }
    }

    pub fn finish(&self, project_id: &str, run: u64) {
        let mut map = self.lock_guard();
        if matches!(map.get(project_id), Some(s) if s.run == run) {
            map.remove(project_id);
        }
    }

    fn lock_guard(&self) -> MutexGuard<'_, HashMap<String, StartRun>> {
        // 锁中毒时继续用内部数据：取消标记是尽力而为的控制面，不该因一次 panic 失效
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }
}


