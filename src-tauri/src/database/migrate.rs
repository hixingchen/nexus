//! 版本化迁移框架（审计 ARCH：此前仅「幂等加列」+ 只作记录用的 schema_version，没有可追溯的
//! 有序迁移记录，也没法安全地追加需要顺序保证的结构变更）。
//!
//! 约定：
//! - 每一处结构变更 = 在 `MIGRATIONS` 末尾追加一条 `Migration`（version 严格递增，
//!   并把 `SCHEMA_VERSION` 同步为新的最大版本）；**一次迁移只做一件事**；
//! - 每条迁移在**独立事务**里执行：失败整体回滚、不登记；成功后写
//!   `schema_migrations(version, name, applied_at)`；
//! - 启动时按 version 升序只跑 `version > MAX(applied)` 的迁移（旧库没有
//!   schema_migrations 表 → applied=0 → 跑基线并补登记）；
//! - 基线迁移（v17）收拢了全部历史结构：CREATE TABLE IF NOT EXISTS + 逐列幂等 ALTER，
//!   对任意旧库/新库都安全——**不许**在迁移里 DROP 用户表（历史教训：版本号不匹配曾
//!   删表重建，用户升级即清空数据）；
//! - `schema_version` 表继续写当前版本号（兼容老诊断与既有测试），但不再充当开关。
//!   旧库版本号仅用于日志提示。

use rusqlite::Connection;

/// 当前最新 schema 版本号 = 最后一条迁移的版本（写进 `schema_version` 兼容列）。
pub(crate) const SCHEMA_VERSION: i32 = 18;

/// 一条有序迁移。
pub(crate) struct Migration {
    pub version: i32,
    pub name: &'static str,
    /// 必须在给定连接/事务内完成本版本的全部结构变更（幂等或可回滚）。
    pub apply: fn(&Connection) -> Result<(), String>,
}

/// 全部迁移（version 严格升序）。结构变更 = 在末尾追加并同步 `SCHEMA_VERSION`。
pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 17,
        name: "baseline",
        apply: apply_baseline,
    },
    Migration {
        version: 18,
        name: "knowledge_last_verified",
        apply: apply_knowledge_last_verified,
    },
];

/// v18：项目知识增加「上次核实时间」列；老行按 `updated_at` 回填（当时写入 = 当时核实）。
///
/// 不改基线（v17 冻结）：已有库已登记 v17 不会重跑，新库按序 17→18 也会得到这一列。
fn apply_knowledge_last_verified(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "ALTER TABLE project_knowledge ADD COLUMN last_verified_at TEXT NOT NULL DEFAULT '';
         UPDATE project_knowledge SET last_verified_at = updated_at WHERE last_verified_at = '';",
    )
    .map_err(|e| format!("迁移 v18（知识库核实时间）失败: {}", e))?;
    Ok(())
}

/// 版本化迁移入口：建登记表 → 读已应用最大版本 → 应用未应用的 → 写兼容版本号。
pub(crate) fn migrate(conn: &Connection) -> Result<(), String> {
    ensure_migrations_table(conn)?;
    // 旧版本号仅用于日志（现在由 schema_migrations 决定哪些迁移要跑）
    let legacy: i32 = if table_exists(conn, "schema_version") {
        conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0)).unwrap_or(0)
    } else {
        0
    };
    if legacy > 0 && legacy != SCHEMA_VERSION {
        log::warn!(
            "schema 版本不兼容 (db={}, code={})，按迁移记录原地升级，不删除任何数据",
            legacy,
            SCHEMA_VERSION
        );
    }
    apply_pending(conn, MIGRATIONS)?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_version (rowid, version) VALUES (1, ?1)",
        [SCHEMA_VERSION],
    )
    .map_err(|e| format!("写入 schema 版本失败: {}", e))?;
    Ok(())
}

fn ensure_migrations_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at TEXT NOT NULL DEFAULT (datetime('now'))
        );",
    )
    .map_err(|e| format!("创建迁移登记表失败: {}", e))
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

/// 已应用的最大迁移版本（无记录 → 0）。
pub(crate) fn applied_version(conn: &Connection) -> Result<i32, String> {
    conn.query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", [], |r| r.get(0))
        .map_err(|e| format!("读取迁移记录失败: {}", e))
}

/// 按 version 升序应用 `migrations` 中尚未应用的；返回本次应用条数。
pub(crate) fn apply_pending(conn: &Connection, migrations: &[Migration]) -> Result<usize, String> {
    let applied = applied_version(conn)?;
    let mut count = 0usize;
    for m in migrations {
        if m.version > applied {
            apply_one(conn, m)?;
            count += 1;
        }
    }
    Ok(count)
}

/// 应用单条迁移：事务内执行 apply + 写登记；任何一步失败整体回滚（不留半截结构、不记已应用）。
fn apply_one(conn: &Connection, m: &Migration) -> Result<(), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("开启迁移事务失败: {}", e))?;
    (m.apply)(&tx).map_err(|e| format!("迁移 v{}（{}）失败: {}", m.version, m.name, e))?;
    tx.execute(
        "INSERT INTO schema_migrations (version, name) VALUES (?1, ?2)",
        rusqlite::params![m.version, m.name],
    )
    .map_err(|e| format!("记录迁移 v{} 失败: {}", m.version, e))?;
    tx.commit()
        .map_err(|e| format!("提交迁移 v{} 失败: {}", m.version, e))?;
    log::info!("[nexus] 数据库迁移 v{}（{}）已应用", m.version, m.name);
    Ok(())
}

/// 基线迁移（v17）：建全部表 + 索引 + 逐列补齐历史列。幂等：任意旧库/新库都安全。
fn apply_baseline(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(BASELINE_DDL)
        .map_err(|e| format!("创建数据库表失败: {}", e))?;

    // 项目名唯一索引兜底（add/update 已做代码层查重；此处防未来新写入路径漏查）。
    // 历史数据若已有重名项目则建索引失败——降级为警告，绝不阻塞启动
    if let Err(e) = conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS idx_projects_name ON projects(name)") {
        log::warn!("[nexus] 创建项目名唯一索引失败（可能已有重名项目，建议手动清理）: {}", e);
    }

    // 增量迁移：老库逐列补齐（幂等——列已存在直接跳过；新库 CREATE 已带全部列）。
    // 新增表结构字段时两条缺一不可：① 上方 CREATE TABLE 加列 ② 此处追加一行
    for (table, column, decl) in MIGRATION_COLUMNS {
        ensure_column(conn, table, column, decl)?;
    }
    Ok(())
}

/// 基线建表 SQL（从 database/mod.rs 的 init_schema 原样迁入）。
const BASELINE_DDL: &str = "
        CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS layout (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS projects (
            id TEXT PRIMARY KEY, name TEXT NOT NULL,
            path TEXT NOT NULL DEFAULT '',
            pinned INTEGER NOT NULL DEFAULT 0,
            sort_index INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE TABLE IF NOT EXISTS services (
            id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            name TEXT NOT NULL, command TEXT NOT NULL DEFAULT '',
            cwd TEXT NOT NULL DEFAULT '',
            watch_paths TEXT NOT NULL DEFAULT '[]',
            watch_include TEXT NOT NULL DEFAULT '*',
            watch_exclude TEXT NOT NULL DEFAULT 'node_modules\n.git\ndist\ntarget\n__pycache__\n.next\nbuild\ncoverage\n*.log',
            env_vars TEXT NOT NULL DEFAULT '{}',
            restart_mode INTEGER NOT NULL DEFAULT 0,
            enabled INTEGER NOT NULL DEFAULT 1,
            show_file_tree INTEGER NOT NULL DEFAULT 1,
            -- 服务卡片的「打开」按钮：默认关；open_port=0 表示自动取唯一监听端口
            open_enabled INTEGER NOT NULL DEFAULT 0,
            open_port INTEGER NOT NULL DEFAULT 0,
            sort_index INTEGER NOT NULL DEFAULT 0,
            tool_commands TEXT NOT NULL DEFAULT '[]',
            -- 重启前构建：只在重启路径执行（启动/开机/崩溃恢复不构建）；空串 = 不构建
            build_command TEXT NOT NULL DEFAULT '',
            build_timeout_secs INTEGER NOT NULL DEFAULT 600,
            -- 开机启动：独立于 enabled/sort_index，仅由 boot_enabled 决定
            boot_enabled INTEGER NOT NULL DEFAULT 0,
            boot_order INTEGER NOT NULL DEFAULT 0,
            boot_check TEXT NOT NULL DEFAULT '',
            boot_required INTEGER NOT NULL DEFAULT 0,
            boot_credential_mode TEXT NOT NULL DEFAULT 's4u',
            -- 本地服务的就绪检查（JSON，空串 = 进程存活即就绪）；与 boot_check 同形状
            health_check TEXT NOT NULL DEFAULT '',
            -- 就绪检查未通过时是否阻塞「全部启动」的后续服务（默认阻断）
            health_required INTEGER NOT NULL DEFAULT 1,
            -- 稳定运行后崩溃是否自动重启（默认开）；本地服务与开机启动器共用
            crash_restart INTEGER NOT NULL DEFAULT 1,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        -- 服务模板库：跨项目复用的服务配置（独立于项目，不随项目删除）
        CREATE TABLE IF NOT EXISTS service_templates (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL, command TEXT NOT NULL DEFAULT '',
            cwd TEXT NOT NULL DEFAULT '',
            watch_paths TEXT NOT NULL DEFAULT '[]',
            watch_include TEXT NOT NULL DEFAULT '*',
            watch_exclude TEXT NOT NULL DEFAULT 'node_modules\n.git\ndist\ntarget\n__pycache__\n.next\nbuild\ncoverage\n*.log',
            env_vars TEXT NOT NULL DEFAULT '{}',
            restart_mode INTEGER NOT NULL DEFAULT 0,
            enabled INTEGER NOT NULL DEFAULT 1,
            show_file_tree INTEGER NOT NULL DEFAULT 1,
            -- 从模板添加服务时一并复制的「打开」配置
            open_enabled INTEGER NOT NULL DEFAULT 0,
            open_port INTEGER NOT NULL DEFAULT 0,
            sort_index INTEGER NOT NULL DEFAULT 0,
            tool_commands TEXT NOT NULL DEFAULT '[]',
            -- 重启前构建：从模板添加服务时复制
            build_command TEXT NOT NULL DEFAULT '',
            build_timeout_secs INTEGER NOT NULL DEFAULT 600,
            -- 模板携带的默认打开工具（从模板添加服务时复制为服务绑定；工具被删时由命令清空）
            open_tool_id TEXT NOT NULL DEFAULT '',
            -- 从模板添加服务时一并复制的崩溃自动重启开关（默认开）
            crash_restart INTEGER NOT NULL DEFAULT 1,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        -- 外部打开工具库（服务右键「用 XX 打开」）：executable 为可执行程序路径，
        -- args 为参数模板（{path} 参数化注入，不经过 shell——避免引号/元字符地狱）。
        -- command 为旧版整串命令（已废弃，仅兼容历史行：executable 为空时按旧格式执行）
        CREATE TABLE IF NOT EXISTS open_tools (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            command TEXT NOT NULL DEFAULT '',
            executable TEXT NOT NULL DEFAULT '',
            args TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        -- 服务 ↔ 打开工具绑定：删除任一侧记录时级联清理
        CREATE TABLE IF NOT EXISTS service_open_tools (
            service_id TEXT PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE,
            tool_id TEXT NOT NULL REFERENCES open_tools(id) ON DELETE CASCADE
        );
        -- AI 规则（全局、单行）：数据库是唯一事实源；启动 dsh 前同步到其全局指令文件。
        -- auto_optimize=1 时 AI 经验追加（append_ai_rule）不弹确认，但仍记历史可回滚。
        CREATE TABLE IF NOT EXISTS ai_rules (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            content TEXT NOT NULL DEFAULT '',
            auto_optimize INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT (datetime('now')),
            last_synced_at TEXT NOT NULL DEFAULT '',
            last_sync_error TEXT NOT NULL DEFAULT ''
        );
        -- 规则版本历史：AI 自动追加/用户手改/恢复默认都留快照，便于回滚
        CREATE TABLE IF NOT EXISTS ai_rules_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            content TEXT NOT NULL,
            reason TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT 'user',
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        -- 项目知识库：AI 跨会话积累的**项目事实**（依赖关系、启动方式、踩坑、约定）。
        -- 随项目删除级联（项目没了，知识不再有意义）；同 (kind, title) 唯一——
        -- AI 用 upsert 更新事实而不是重复追加（重复条目会让注入摘要互相矛盾）。
        CREATE TABLE IF NOT EXISTS project_knowledge (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            kind TEXT NOT NULL DEFAULT 'note',
            title TEXT NOT NULL,
            content TEXT NOT NULL,
            source TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now')),
            UNIQUE(project_id, kind, title)
        );
        CREATE INDEX IF NOT EXISTS idx_project_knowledge_project ON project_knowledge(project_id);
        -- 服务按项目过滤是主查询路径（列表/运行状态/启动全部），缺索引时全表扫描
        CREATE INDEX IF NOT EXISTS idx_services_project_id ON services(project_id);
        -- 反向查询（某工具被哪些服务绑定）：删除工具前查引用、绑定列表展示都走此列
        CREATE INDEX IF NOT EXISTS idx_service_open_tools_tool_id ON service_open_tools(tool_id);
    ";

/// 历史上各版本逐步新增的列。老库缺列时 ALTER TABLE 补上（含默认值，旧行无副作用），
/// 新库创建时已含、跳过。覆盖全部历史版本 → 任意旧库首次打开即原地升级为当前结构
pub(crate) const MIGRATION_COLUMNS: &[(&str, &str, &str)] = &[
    ("projects", "pinned", "INTEGER NOT NULL DEFAULT 0"),
    ("projects", "sort_index", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "watch_paths", "TEXT NOT NULL DEFAULT '[]'"),
    ("services", "watch_include", "TEXT NOT NULL DEFAULT '*'"),
    ("services", "watch_exclude", "TEXT NOT NULL DEFAULT 'node_modules\n.git\ndist\ntarget\n__pycache__\n.next\nbuild\ncoverage\n*.log'"),
    ("services", "env_vars", "TEXT NOT NULL DEFAULT '{}'"),
    ("services", "restart_mode", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "enabled", "INTEGER NOT NULL DEFAULT 1"),
    ("services", "show_file_tree", "INTEGER NOT NULL DEFAULT 1"),
    ("services", "open_enabled", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "open_port", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "sort_index", "INTEGER NOT NULL DEFAULT 0"),
    ("service_templates", "open_enabled", "INTEGER NOT NULL DEFAULT 0"),
    ("service_templates", "open_port", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "tool_commands", "TEXT NOT NULL DEFAULT '[]'"),
    ("services", "build_command", "TEXT NOT NULL DEFAULT ''"),
    ("services", "build_timeout_secs", "INTEGER NOT NULL DEFAULT 600"),
    ("services", "boot_enabled", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "boot_order", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "boot_check", "TEXT NOT NULL DEFAULT ''"),
    ("services", "boot_required", "INTEGER NOT NULL DEFAULT 0"),
    ("services", "boot_credential_mode", "TEXT NOT NULL DEFAULT 's4u'"),
    ("services", "health_check", "TEXT NOT NULL DEFAULT ''"),
    ("services", "health_required", "INTEGER NOT NULL DEFAULT 1"),
    ("services", "crash_restart", "INTEGER NOT NULL DEFAULT 1"),
    ("open_tools", "executable", "TEXT NOT NULL DEFAULT ''"),
    ("open_tools", "args", "TEXT NOT NULL DEFAULT ''"),
    ("service_templates", "open_tool_id", "TEXT NOT NULL DEFAULT ''"),
    ("service_templates", "crash_restart", "INTEGER NOT NULL DEFAULT 1"),
    ("service_templates", "build_command", "TEXT NOT NULL DEFAULT ''"),
    ("service_templates", "build_timeout_secs", "INTEGER NOT NULL DEFAULT 600"),
];

/// 幂等加列：列已存在则跳过（pragma_table_info 表值函数）
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<(), String> {
    let exists: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name=?2",
        rusqlite::params![table, column],
        |r| r.get(0),
    ).unwrap_or(false);
    if exists { return Ok(()); }
    conn.execute_batch(&format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, decl))
        .map_err(|e| format!("迁移数据库（加列 {}.{}）失败: {}", table, column, e))?;
    log::info!("[nexus] 数据库迁移: {}.{} 已添加", table, column);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        Connection::open_in_memory().expect("内存库")
    }

    #[test]
    fn latest_migration_matches_schema_version_and_is_ordered() {
        assert_eq!(MIGRATIONS.last().map(|m| m.version), Some(SCHEMA_VERSION));
        for w in MIGRATIONS.windows(2) {
            assert!(w[0].version < w[1].version, "迁移版本必须严格递增: {:?}", w.iter().map(|m| m.version).collect::<Vec<_>>());
        }
    }

    #[test]
    fn baseline_is_recorded_once_and_rerun_is_noop() {
        let conn = mem();
        crate::database::init_schema(&conn).expect("建表");
        let rows: Vec<(i32, String)> = conn
            .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected: Vec<(i32, String)> =
            MIGRATIONS.iter().map(|m| (m.version, m.name.to_string())).collect();
        assert_eq!(rows, expected);
        // 再跑一次：不重复登记、不报错（幂等）
        crate::database::init_schema(&conn).expect("再次初始化");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0)).unwrap();
        assert_eq!(n, MIGRATIONS.len() as i64, "重复初始化不得重复登记迁移");
    }

    #[test]
    fn failed_migration_rolls_back_and_is_not_recorded() {
        let conn = mem();
        ensure_migrations_table(&conn).unwrap();
        let failing: &[Migration] = &[
            Migration { version: 100, name: "ok", apply: |c| c.execute_batch("CREATE TABLE t_ok (id INTEGER);").map_err(|e| e.to_string()) },
            Migration { version: 101, name: "bad", apply: |c| { c.execute_batch("CREATE TABLE t_bad (id INTEGER);").map_err(|e| e.to_string())?; Err("boom".into()) } },
        ];
        let err = apply_pending(&conn, failing).unwrap_err();
        assert!(err.contains("boom"), "错误要带原因: {}", err);
        // 成功的 v100 已登记；失败的 v101 整体回滚：表不存在、未登记
        let ok: i64 = conn.query_row("SELECT COUNT(*) FROM schema_migrations WHERE version=100", [], |r| r.get(0)).unwrap();
        assert_eq!(ok, 1);
        let bad: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name='t_bad'", [], |r| r.get(0)).unwrap();
        assert_eq!(bad, 0, "失败迁移必须整体回滚（不留半截结构）");
        let n101: i64 = conn.query_row("SELECT COUNT(*) FROM schema_migrations WHERE version=101", [], |r| r.get(0)).unwrap();
        assert_eq!(n101, 0, "失败迁移不得登记为已应用");
    }

    #[test]
    fn future_migration_runs_after_baseline_and_is_not_reapplied() {
        let conn = mem();
        crate::database::init_schema(&conn).unwrap();
        let next = SCHEMA_VERSION + 1;
        let extra: &[Migration] = &[Migration { version: next, name: "add_demo", apply: |c| c.execute_batch("CREATE TABLE t_demo (id INTEGER)").map_err(|e| e.to_string()) }];
        assert_eq!(apply_pending(&conn, extra).unwrap(), 1);
        assert_eq!(applied_version(&conn).unwrap(), next);
        // 再跑：已应用的不重跑
        assert_eq!(apply_pending(&conn, extra).unwrap(), 0);
    }

    #[test]
    fn legacy_db_without_migration_table_is_baselined() {
        // 老库（只有 schema_version=3 的标记表）→ 没有 schema_migrations → 跑基线并补登记
        let conn = mem();
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL); INSERT INTO schema_version (rowid, version) VALUES (1, 3);").unwrap();
        crate::database::init_schema(&conn).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM schema_migrations WHERE version=?1", [SCHEMA_VERSION], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let v: i32 = conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn v18_adds_last_verified_and_backfills_from_updated_at() {
        // 只跑到 v18 之前的库：project_knowledge 没有 last_verified_at 列、已有旧行
        let conn = mem();
        ensure_migrations_table(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE project_knowledge (id TEXT PRIMARY KEY, updated_at TEXT NOT NULL);
             INSERT INTO project_knowledge (id, updated_at) VALUES ('k1', '2026-01-02 03:04:05');",
        )
        .unwrap();
        let v18 = &MIGRATIONS[1..];
        assert_eq!(apply_pending(&conn, v18).unwrap(), 1);
        let verified: String = conn
            .query_row("SELECT last_verified_at FROM project_knowledge WHERE id='k1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(verified, "2026-01-02 03:04:05", "老行按 updated_at 回填核实时间");
        assert_eq!(applied_version(&conn).unwrap(), SCHEMA_VERSION);
    }
}
