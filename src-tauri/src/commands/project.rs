use tauri::{Manager, State};
use crate::AppState;
use crate::models::{Project, ProjectDetail};
use crate::database::query_services_by_project;
use crate::commands::process::DeleteResult;
#[cfg(test)]
use crate::database::projects::project_lookup_error;

/// 获取所有项目（不含服务详情，列表用）
#[tauri::command]
pub fn get_projects(state: State<AppState>) -> Result<Vec<Project>, String> {
    crate::database::projects::list_projects(&state.db)
}

/// 获取项目详情（含所有服务）。
///
/// 结构化错误：项目确实不存在 → `project_not_found`（前端据此才清掉"上次选中的项目"）；
/// 其它 DB 错误是 `error`（瞬时故障，前端不得把选中项目写死清空）。
#[tauri::command]
pub fn get_project_detail(
    state: State<AppState>,
    project_id: String,
) -> Result<ProjectDetail, crate::error::AppError> {
    if project_id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    let (project, services) = crate::database::projects::project_detail(&state.db, &project_id)
        .map_err(|msg| {
            // 数据库层返回的是字符串文案；"项目不存在"是 project_lookup_error 的专属文案，
            // 在这里升级成稳定 code（其余错误保持通用 `error`）。
            if msg == "项目不存在" {
                crate::error::AppError::new("project_not_found", msg)
            } else {
                crate::error::AppError::from(msg)
            }
        })?;
    Ok(ProjectDetail { project, services })
}

/// 创建项目
#[tauri::command]
pub fn add_project(state: State<AppState>, name: String, path: String) -> Result<Project, String> {
    if name.trim().is_empty() { return Err("项目名称不能为空".into()); }
    let path = path.trim().replace('\\', "/");
    if path.is_empty() { return Err("项目路径不能为空".into()); }
    if !std::path::Path::new(&path).is_dir() {
        return Err("项目路径不存在或不是目录".into());
    }
    // 项目路径会直接成为文件访问白名单的根：新路径必须是用户经原生选择器确认过的目录
    // （见 commands/paths.rs 的"配置路径收口"），驱动器根/系统目录等一律拒绝
    state.paths.ensure_config_dir_allowed(&state.db, &path, "项目路径")?;
    write_project_add(&state.db, &name, &path)
}

/// `add_project` 的 DB 部分（抽成自由函数以便测试：命令壳需要 `State<AppState>`，
/// 而"新项目排在哪一位"这条语义值得被钉住——与 `write_project_duplicate` 同一范式）
fn write_project_add(db: &crate::database::Database, name: &str, path: &str) -> Result<Project, String> {
    // SQL / 排序语义在 database::projects（仓储层）
    crate::database::projects::add_project(db, name, path)
}

/// 更新项目
#[tauri::command]
pub fn update_project(state: State<AppState>, id: String, name: String, path: String) -> Result<(), String> {
    if id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    if name.trim().is_empty() { return Err("项目名称不能为空".into()); }
    let path = path.trim().replace('\\', "/");
    if path.is_empty() { return Err("项目路径不能为空".into()); }
    if !std::path::Path::new(&path).is_dir() {
        return Err("项目路径不存在或不是目录".into());
    }
    // 项目路径会直接成为文件访问白名单的根：新路径必须是用户经原生选择器确认过的目录
    // （见 commands/paths.rs 的"配置路径收口"），驱动器根/系统目录等一律拒绝
    state.paths.ensure_config_dir_allowed(&state.db, &path, "项目路径")?;
    // SQL 在 database::projects（仓储层）
    crate::database::projects::update_project(&state.db, &id, name.trim(), &path)
}

/// 删除项目（先停进程，再删数据；进程清理含长等待 → 异步执行避免阻塞 IPC）
#[tauri::command]
pub async fn delete_project(app: tauri::AppHandle, id: String) -> Result<DeleteResult, String> {
    if id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 1. 查询项目下的服务（在 DB 锁外）；带名字，停止失败的提示才能说清是哪个服务
        let services: Vec<(String, String)> = state.db.with_conn(|conn| {
            Ok(query_services_by_project(conn, &id)?
                .into_iter().map(|s| (s.id, s.name)).collect())
        })?;

        // 2. 停止所有运行中的服务进程（不论是否配置了开机自启）。
        // 失败必须带回前端：项目记录删掉后界面里再没有入口，用户只能在现场处理。
        // 仍继续删除：用户要的是删掉项目，不该因为一个停止失败而拒绝。残留进程由应用级
        // Job Object（KILL_ON_JOB_CLOSE）在 Nexus 退出时兜底回收。
        let mut stop_warnings = Vec::new();
        for (sid, name) in &services {
            // 开机启动器拥有的服务不在本地进程表里：优先走 runner，失联时按 PID 兜底结束
            if let Err(e) = crate::commands::boot::stop_boot_service(sid) {
                log::warn!("删除项目 {} 时停止开机启动器服务 {} 失败：{}", id, sid, e);
                stop_warnings.push(format!("「{}」停止开机启动实例失败：{}", name, e));
            }
            if let Err(e) = state.process_mgr.stop(sid) {
                log::warn!("删除项目 {} 时停止服务 {} 失败（进程可能残留至应用退出）：{}", id, sid, e);
                stop_warnings.push(format!("「{}」停止本地进程失败：{}", name, e));
            }
        }

        // 3. 停止文件监听（避免已删除项目的 watcher 线程泄漏并持续发送事件）。
        // 失败必须留痕（CQ-30）：残留的 watcher 线程会对**已删除**的项目继续发变更事件、
        // 弹「需要重启 X」，而项目已不存在、UI 里再没有入口关掉它
        if let Err(e) = state.file_watcher.stop_watching(&id) {
            log::warn!("删除项目 {} 时停止文件监听失败（残留监听会对已删除的项目报变更）：{}", id, e);
        }

        // 4. 删除数据库记录（级联删除服务；SQL 在 database::projects）
        crate::database::projects::delete_project(&state.db, &id)?;
        // 5. 重写开机启动 manifest：删除项目后不能再让 runner 下次开机启动已不存在的服务
        if let Err(e) = crate::core::boot::sync_all_manifests(&state.db) {
            log::warn!("删除项目 {} 后同步开机启动 manifest 失败: {}", id, e);
        } else {
            crate::commands::boot::reload_all_if_running();
        }
        Ok(DeleteResult { stop_warnings })
    }).await.map_err(|e| format!("删除项目任务失败: {}", e))?
}

/// 复制项目（含所有服务配置）
#[tauri::command]
pub fn duplicate_project(state: State<AppState>, id: String) -> Result<Project, String> {
    if id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    write_project_duplicate(&state.db, &id)
}

/// `duplicate_project` 的 DB 部分（抽成自由函数以便测试：命令壳需要 `State<AppState>`，
/// 而这里真正要守门的是那份列清单——`project.rs` 此前 `#[test]` 数为 0）
fn write_project_duplicate(db: &crate::database::Database, id: &str) -> Result<Project, String> {
    // SQL / 复制事务在 database::projects（仓储层）
    crate::database::projects::duplicate_project(db, id)
}

/// 切换项目**收藏**状态（界面上叫「收藏」；字段名仍是 `pinned`，不动库结构）。
///
/// 取消收藏**不改变 sort_index**：它回到自己原来的位置。收藏/取消收藏是一个开关，
/// 开关带"改变顺序"的副作用最容易让人意外（而且只有取消时才发现）——顺序要变，
/// 应该是用户显式拖动，而不是点收藏的副作用。
#[tauri::command]
pub fn toggle_pin_project(state: State<AppState>, id: String) -> Result<bool, String> {
    if id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    crate::database::projects::toggle_pin(&state.db, &id)
}

/* ---- Tests ---- */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{init_schema, Database};
    use std::collections::BTreeMap;

    /// 只有 QueryReturnedNoRows 才是“项目不存在”；其它 DB 错误不能伪装成删除。
    /// 前端拿这句话决定是否把选中项目落库清空。
    #[test]
    fn test_project_lookup_error_only_maps_no_rows() {
        assert_eq!(project_lookup_error(rusqlite::Error::QueryReturnedNoRows), "项目不存在");
        let msg = project_lookup_error(rusqlite::Error::InvalidQuery);
        assert!(msg.starts_with("读取项目失败"), "瞬时 DB 错误必须保留原文: {}", msg);
    }

    /// 某表在 schema 里的列名（**运行时枚举**，不写死）
    fn columns_of(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table)).expect("读列信息");
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .expect("读列信息")
            .map(|r| r.expect("列信息行"))
            .collect();
        names
    }

    /// 取一行为「列名 → 值的文本形式」（列名来自 `SELECT *` 的运行时枚举）
    ///
    /// 为什么不逐字段写断言：那样测试自己就成了**又一份手工列清单**——给 `services`
    /// 加一列时它同样会漏，而"这一列没被复制"正是本测试要发现的东西。
    fn row_map(conn: &rusqlite::Connection, sql: &str, id: &str) -> BTreeMap<String, String> {
        let mut stmt = conn.prepare(sql).expect("prepare");
        // rusqlite 0.41 起 `column_names()` 直接返回迭代器（旧版返回 &[&str]）
        let cols: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut rows = stmt.query([id]).expect("query");
        let row = rows.next().expect("query 应成功").expect("应恰好有一行");
        cols.iter()
            .enumerate()
            .map(|(i, c)| {
                let s = match row.get_ref(i).expect("取值") {
                    rusqlite::types::ValueRef::Null => "<null>".to_string(),
                    rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                    rusqlite::types::ValueRef::Real(f) => f.to_string(),
                    rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                    rusqlite::types::ValueRef::Blob(b) => format!("<blob {}B>", b.len()),
                };
                (c.clone(), s)
            })
            .collect()
    }

    /// 插入一个「**每一列都是非默认值**」的服务
    ///
    /// 列清单取自 `PRAGMA table_info`：给 `services` 加一列时本函数会 panic 提醒补值。
    /// 少了这道提醒，新列会在 fixture 里静默取 DEFAULT，于是"duplicate_project 没复制它"
    /// 也就跟着测不出来了——那正是这个测试存在的理由。
    fn insert_full_service(conn: &rusqlite::Connection, project_id: &str, id: &str) {
        // 刻意留空、由 DB 默认值填充的列：created_at 的语义是"这行是什么时候建的"，
        // 副本取复制时刻才是对的（见断言处的同名豁免）
        const ALLOW_DEFAULT: &[&str] = &["created_at"];
        let vals: BTreeMap<&str, String> = BTreeMap::from([
            ("id", id.to_string()),
            ("project_id", project_id.to_string()),
            ("name", "构建服务".to_string()),
            ("command", "npm run build".to_string()),
            ("cwd", "C:/p/sub".to_string()),
            ("watch_paths", r#"["C:/p/sub/src"]"#.to_string()),
            ("watch_include", "*.ts".to_string()),
            ("watch_exclude", "target".to_string()),
            ("env_vars", "NODE_ENV=production".to_string()),
            ("restart_mode", "2".to_string()),
            ("enabled", "0".to_string()),
            ("show_file_tree", "0".to_string()),
            ("open_enabled", "1".to_string()),
            ("open_port", "3000".to_string()),
            ("sort_index", "7".to_string()),
            ("tool_commands", r#"[{"id":"t1","name":"build","command":"npm run build","timeout_secs":1800}]"#.to_string()),
            ("build_command", "npm run build:prod".to_string()),
            ("build_timeout_secs", "1200".to_string()),
            ("boot_enabled", "1".to_string()),
            ("boot_order", "3".to_string()),
            ("boot_check", r#"{"type":"tcp","host":"127.0.0.1","port":3306,"timeoutSecs":60}"#.to_string()),
            ("boot_required", "1".to_string()),
            ("boot_credential_mode", "password".to_string()),
            ("health_check", r#"{"type":"tcp","host":"127.0.0.1","port":5432,"timeoutSecs":30}"#.to_string()),
            // 阻断开关取非默认值（1）：副本必须原样复制，不能落回默认
            ("health_required", "0".to_string()),
            // 关闭状态（非默认值 1）：副本必须原样复制这个开关
            ("crash_restart", "0".to_string()),
        ]);

        let missing: Vec<String> = columns_of(conn, "services")
            .into_iter()
            .filter(|c| !vals.contains_key(c.as_str()) && !ALLOW_DEFAULT.contains(&c.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "services 新增了列 {:?}：请在本 fixture 里给它一个非默认值，\
             否则「该列没被复制」在这条测试里测不出来",
            missing
        );

        let cols: Vec<String> = columns_of(conn, "services")
            .into_iter()
            .filter(|c| vals.contains_key(c.as_str()))
            .collect();
        let sql = format!(
            "INSERT INTO services ({}) VALUES ({})",
            cols.join(", "),
            (1..=cols.len()).map(|i| format!("?{}", i)).collect::<Vec<_>>().join(", ")
        );
        let params: Vec<&dyn rusqlite::ToSql> =
            cols.iter().map(|c| vals.get(c.as_str()).unwrap() as &dyn rusqlite::ToSql).collect();
        conn.execute(&sql, params.as_slice()).expect("插入服务");
    }

    /// 建库 + 一个项目 + 一个满配置服务 + 一条打开工具绑定
    fn seed() -> Database {
        let conn = rusqlite::Connection::open_in_memory().expect("内存库");
        init_schema(&conn).expect("建表");
        conn.execute(
            "INSERT INTO projects (id, name, path, pinned, sort_index) VALUES ('p1','P','C:/p',1,0)",
            [],
        ).expect("插入项目");
        insert_full_service(&conn, "p1", "s1");
        conn.execute(
            "INSERT INTO open_tools (id, name) VALUES ('tool1','T')", [],
        ).expect("插入打开工具");
        conn.execute(
            "INSERT INTO service_open_tools (service_id, tool_id) VALUES ('s1','tool1')", [],
        ).expect("插入绑定");
        Database::from_connection(conn)
    }

    /// ARCH-13①：`duplicate_project` 逐字段回归——「列清单没漏」的守门人。
    ///
    /// 背景：`services` 的列清单在仓库里有 4 份手工副本（3 处 INSERT/UPDATE + 这里的
    /// 复制）。给表加字段时漏掉 `duplicate_project` 那份**不会报错**：新列有 DEFAULT，
    /// 复制会成功写出一批"新字段全是默认值"的服务，配置悄悄与非复制版本不一致，
    /// 且没有任何测试会失败。
    #[test]
    fn test_duplicate_project_copies_every_service_column() {
        let db = seed();
        let copy = write_project_duplicate(&db, "p1").expect("复制应成功");

        assert_eq!(copy.name, "P_copy", "副本名应带 _copy 后缀");
        assert_eq!(copy.path, "C:/p", "路径原样保留");
        assert!(!copy.pinned, "副本不继承置顶（与 add_project 的语义一致）");

        db.with_conn(|conn| {
            let src = row_map(conn, "SELECT * FROM services WHERE project_id=?1", "p1");
            let dup = row_map(conn, "SELECT * FROM services WHERE project_id=?1", &copy.id);

            // 这几列**本来就该不同**：
            // - id/project_id 是新生成的；created_at 取复制时刻（副本的"创建时间"就是现在）；
            // - 开机启动四项是**有意重置**的：副本若继承 boot_enabled=1，两个项目会在
            //   下一次开机各启动一份同样的服务（抢端口），所以复制项目不复制开机启动。
            // 其余每一列都必须逐字一致——不一致即说明那列没进 duplicate_project 的列清单。
            let mut compared = 0;
            for (col, want) in &src {
                if matches!(col.as_str(), "id" | "project_id" | "created_at") { continue; }
                if matches!(
                    col.as_str(),
                    "boot_enabled" | "boot_order" | "boot_check" | "boot_required" | "boot_credential_mode"
                ) {
                    continue;
                }
                assert_eq!(
                    dup.get(col).map(String::as_str),
                    Some(want.as_str()),
                    "列「{}」没被复制（副本拿到了默认值）",
                    col
                );
                compared += 1;
            }
            assert!(compared >= 12, "比对到的列太少（{}），fixture 或 SQL 可能退化了", compared);
            // 开机启动被重置：副本不会在下次开机时与源项目抢同一套服务
            for col in ["boot_enabled", "boot_order", "boot_required"] {
                assert_eq!(dup.get(col).map(String::as_str), Some("0"), "复制项目应重置 {}", col);
            }
            assert_eq!(dup.get("boot_check").map(String::as_str), Some(""), "复制项目应清空 boot_check");
            assert_eq!(
                dup.get("boot_credential_mode").map(String::as_str),
                Some("s4u"),
                "复制项目应把凭据模式重置为 s4u",
            );

            // 打开工具绑定随服务一起复制
            let bound: String = conn
                .query_row(
                    "SELECT tool_id FROM service_open_tools WHERE service_id=(SELECT id FROM services WHERE project_id=?1)",
                    [&copy.id],
                    |r| r.get(0),
                )
                .expect("副本服务应保留打开工具绑定");
            assert_eq!(bound, "tool1");
            Ok(())
        })
        .unwrap();
    }

    /// 新项目要排在**最前**（`sort_index = MIN - 1`），而不是追加到末尾。
    ///
    /// 为什么是这个方向：项目列表**没有拖拽排序**，所以 sort_index 实际就是"添加顺序"，
    /// 而最新添加的正是刚要用那个——追加到末尾等于把它放在离用户最远的地方。
    /// 复制出来的项目同理（它也是"刚建的项目"）。
    #[test]
    fn test_new_project_goes_first_and_copy_too() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO projects (id, name, path, sort_index) VALUES
                ('p1','旧一','C:/a',0), ('p2','旧二','C:/b',1);",
        ).unwrap();
        let db = Database::from_connection(conn);

        // 走真实的插入路径（命令壳只多一层 IPC 编解码）
        let created = write_project_add(&db, "新项目", "C:/new").expect("新建项目");
        assert_eq!(created.sort_index, -1, "新项目应取 MIN-1");

        let ordered: Vec<String> = db.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT name FROM projects ORDER BY pinned DESC, sort_index",
            ).unwrap();
            let v = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap()
                .map(|r| r.unwrap()).collect();
            Ok(v)
        }).unwrap();
        assert_eq!(ordered, vec!["新项目", "旧一", "旧二"], "新项目应排在最前");

        // 复制出来的项目也一样在最前
        let copy = write_project_duplicate(&db, "p1").expect("复制项目");
        assert_eq!(copy.sort_index, -2, "副本也应取 MIN-1");
    }
}
