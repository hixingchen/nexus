//! 按服务**工作目录里的真实项目配置**生成常用工具命令建议。
//!
//! 不按启动命令硬编码技术栈映射——同名命令在真实项目里未必有对应的构建/测试
//! 脚本。这里直接读目录里的配置文件：
//! - `package.json`：只取实际存在的 scripts（build/compile/dist/bundle/test/lint/clean），
//!   包管理器按锁文件判断（pnpm/yarn/bun/npm）；
//! - `pom.xml` / `build.gradle(.kts)`：Maven / Gradle 项目，优先使用项目自带的 wrapper；
//! - `go.mod` / `Cargo.toml` / `*.sln` / `*.csproj`：Go / Rust / .NET；
//! - `Makefile`：只取实际定义的 build/test/clean target；
//! - `manage.py` / `requirements.txt`：Django / pip 的常用命令。
//!
//! 唯一的用途：**创建服务时确定性预填工具命令**（AI 通过 MCP `add_service`
//! 直接创建，以及手动面板保存 / 从模板添加）。前端不再提供"点击添加"的建议，
//! 用户要自定义工具命令就在编辑面板里逐条填写。
//!
//! 找不到可识别的配置就返回空列表——宁可不猜，也不给出项目里不存在的命令。

use std::path::Path;

use crate::models::ToolCommand;

/// 构建 / 测试类建议的超时（秒）：30 分钟，足够覆盖常见项目
const BUILD_TIMEOUT_SECS: u64 = 1800;
/// 单个配置文件读取上限：package.json 可能被人为撑大，避免创建服务时读进大文件
const MAX_CONFIG_BYTES: u64 = 512 * 1024;
/// 建议条数上限：右键菜单不该被工具命令淹没
const MAX_SUGGESTIONS: usize = 8;

fn mk(name: &str, command: String, build: bool) -> ToolCommand {
    ToolCommand {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_string(),
        command,
        timeout_secs: if build { Some(BUILD_TIMEOUT_SECS) } else { None },
    }
}

/// 读一个小配置文件的文本；不存在 / 超限 / 非 UTF-8 一律当作没有
fn read_config(dir: &Path, name: &str) -> Option<String> {
    let path = dir.join(name);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

fn exists(dir: &Path, name: &str) -> bool {
    dir.join(name).is_file()
}

/// Node 项目：只取 package.json 里**真实存在**的语义 scripts。
///
/// 命令名映射只是"哪一类算构建/测试"的分类，具体执行哪个 script 完全来自文件本身；
/// scripts 里没有的类别不会出现。
fn node_suggestions(dir: &Path) -> Vec<ToolCommand> {
    let Some(text) = read_config(dir, "package.json") else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(scripts) = value.get("scripts").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    let pm = if exists(dir, "pnpm-lock.yaml") {
        "pnpm"
    } else if exists(dir, "yarn.lock") {
        "yarn"
    } else if exists(dir, "bun.lockb") || exists(dir, "bun.lock") {
        "bun"
    } else {
        "npm"
    };
    // (语义类别, scripts 键候选, 显示名, 是否构建类)；同一显示名只取第一个命中的键
    const SEMANTIC: &[(&str, &[&str], &str, bool)] = &[
        ("build", &["build", "compile", "dist", "bundle"], "构建", true),
        ("test", &["test", "tests"], "测试", true),
        ("lint", &["lint", "eslint"], "Lint", false),
        ("clean", &["clean"], "清理", false),
    ];
    let mut out = Vec::new();
    for (_kind, keys, label, build) in SEMANTIC {
        let hit = keys
            .iter()
            .find_map(|key| scripts.keys().find(|k| k.eq_ignore_ascii_case(key)));
        if let Some(actual) = hit {
            out.push(mk(label, format!("{} run {}", pm, actual), *build));
        }
    }
    out
}

fn maven_suggestions(dir: &Path) -> Vec<ToolCommand> {
    if !exists(dir, "pom.xml") {
        return Vec::new();
    }
    let invoker = if exists(dir, "mvnw.cmd") {
        "mvnw.cmd"
    } else if exists(dir, "mvnw") {
        "./mvnw"
    } else {
        "mvn"
    };
    vec![
        mk("打包", format!("{} clean package -DskipTests", invoker), true),
        mk("测试", format!("{} test", invoker), true),
        mk("清理", format!("{} clean", invoker), false),
    ]
}

fn gradle_suggestions(dir: &Path) -> Vec<ToolCommand> {
    if !exists(dir, "build.gradle") && !exists(dir, "build.gradle.kts") {
        return Vec::new();
    }
    let invoker = if exists(dir, "gradlew.bat") {
        "gradlew.bat"
    } else if exists(dir, "gradlew") {
        "./gradlew"
    } else {
        "gradle"
    };
    vec![
        mk("构建", format!("{} build", invoker), true),
        mk("测试", format!("{} test", invoker), true),
        mk("清理", format!("{} clean", invoker), false),
    ]
}

fn go_suggestions(dir: &Path) -> Vec<ToolCommand> {
    if !exists(dir, "go.mod") {
        return Vec::new();
    }
    vec![
        mk("构建", "go build ./...".into(), true),
        mk("测试", "go test ./...".into(), true),
        mk("整理依赖", "go mod tidy".into(), false),
    ]
}

fn cargo_suggestions(dir: &Path) -> Vec<ToolCommand> {
    if !exists(dir, "Cargo.toml") {
        return Vec::new();
    }
    vec![
        mk("构建", "cargo build".into(), true),
        mk("测试", "cargo test".into(), true),
        mk("发布构建", "cargo build --release".into(), true),
    ]
}

fn dotnet_suggestions(dir: &Path) -> Vec<ToolCommand> {
    // .NET 工程文件在顶层（sln 或 csproj）；不递归扫描子目录
    let has_project = std::fs::read_dir(dir)
        .map(|entries| {
            entries.flatten().any(|e| {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                name.ends_with(".sln") || name.ends_with(".csproj")
            })
        })
        .unwrap_or(false);
    if !has_project {
        return Vec::new();
    }
    vec![
        mk("构建", "dotnet build".into(), true),
        mk("测试", "dotnet test".into(), true),
    ]
}

/// Makefile：只取文件里**实际定义**的 build/test/clean target。
fn make_suggestions(dir: &Path) -> Vec<ToolCommand> {
    let text = read_config(dir, "Makefile").or_else(|| read_config(dir, "makefile"));
    let Some(text) = text else {
        return Vec::new();
    };
    let targets: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with('\t') && !line.starts_with('#'))
        .filter_map(|line| line.split_once(':'))
        .map(|(name, _)| name.trim())
        .collect();
    let mut out = Vec::new();
    for (target, label, build) in [("build", "构建", true), ("test", "测试", true), ("clean", "清理", false)] {
        if targets.contains(&target) {
            out.push(mk(label, format!("make {}", target), build));
        }
    }
    out
}

fn python_suggestions(dir: &Path) -> Vec<ToolCommand> {
    let mut out = Vec::new();
    if exists(dir, "manage.py") {
        out.push(mk("迁移数据库", "python manage.py migrate".into(), false));
        out.push(mk("收集静态文件", "python manage.py collectstatic --noinput".into(), false));
    }
    if exists(dir, "requirements.txt") {
        out.push(mk("安装依赖", "pip install -r requirements.txt".into(), false));
    }
    out
}

/// 生成建议：按目录里的真实配置文件探测，未识别的项目返回空列表。
pub fn suggest_tool_commands_for_dir(dir: &Path) -> Vec<ToolCommand> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for batch in [
        node_suggestions(dir),
        maven_suggestions(dir),
        gradle_suggestions(dir),
        go_suggestions(dir),
        cargo_suggestions(dir),
        dotnet_suggestions(dir),
        make_suggestions(dir),
        python_suggestions(dir),
    ] {
        out.extend(batch);
    }
    // 同一命令只保留一条（例如多类配置并存时的重复项）
    let mut seen = std::collections::HashSet::new();
    out.retain(|c| seen.insert(c.command.clone()));
    out.truncate(MAX_SUGGESTIONS);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir()
            .join(format!("nexus-tool-sugg-{}-{}", tag, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).expect("建临时目录");
        p
    }

    fn commands(dir: &Path) -> Vec<String> {
        suggest_tool_commands_for_dir(dir)
            .into_iter()
            .map(|c| c.command)
            .collect()
    }

    #[test]
    fn package_json_uses_real_scripts_and_lockfile_pm() {
        let dir = temp_dir("node");
        std::fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"dev":"vite","build":"vite build","test":"vitest","lint":"eslint ."}}"#,
        )
        .unwrap();
        assert_eq!(
            commands(&dir),
            vec!["npm run build", "npm run test", "npm run lint"],
        );

        // 锁文件决定包管理器
        std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(
            commands(&dir),
            vec!["pnpm run build", "pnpm run test", "pnpm run lint"],
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn package_json_only_lists_existing_scripts() {
        let dir = temp_dir("node-partial");
        // 只有 compile 脚本：构建类用真实键 compile；没有 test/lint 就不出
        std::fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"dev":"vite","compile":"tsc"}}"#,
        )
        .unwrap();
        assert_eq!(commands(&dir), vec!["npm run compile"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_project_prefers_wrapper() {
        let dir = temp_dir("maven");
        std::fs::write(dir.join("pom.xml"), "<project/>").unwrap();
        assert_eq!(
            commands(&dir),
            vec![
                "mvn clean package -DskipTests",
                "mvn test",
                "mvn clean",
            ],
        );
        std::fs::write(dir.join("mvnw.cmd"), "").unwrap();
        assert_eq!(
            commands(&dir)[0],
            "mvnw.cmd clean package -DskipTests",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gradle_go_cargo_dotnet() {
        let dir = temp_dir("others");
        std::fs::write(dir.join("build.gradle.kts"), "").unwrap();
        std::fs::write(dir.join("gradlew.bat"), "").unwrap();
        assert_eq!(
            commands(&dir),
            vec!["gradlew.bat build", "gradlew.bat test", "gradlew.bat clean"],
        );

        let dir2 = temp_dir("go");
        std::fs::write(dir2.join("go.mod"), "module x").unwrap();
        assert_eq!(
            commands(&dir2),
            vec!["go build ./...", "go test ./...", "go mod tidy"],
        );

        let dir3 = temp_dir("cargo");
        std::fs::write(dir3.join("Cargo.toml"), "[package]").unwrap();
        assert_eq!(
            commands(&dir3),
            vec!["cargo build", "cargo test", "cargo build --release"],
        );

        let dir4 = temp_dir("dotnet");
        std::fs::write(dir4.join("App.csproj"), "<Project/>").unwrap();
        assert_eq!(commands(&dir4), vec!["dotnet build", "dotnet test"]);

        for d in [dir, dir2, dir3, dir4] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn makefile_only_lists_defined_targets() {
        let dir = temp_dir("make");
        std::fs::write(
            dir.join("Makefile"),
            "build:\n\tgo build ./...\n\nclean:\n\trm -rf dist\n",
        )
        .unwrap();
        assert_eq!(commands(&dir), vec!["make build", "make clean"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unrecognized_or_missing_dir_yields_nothing() {
        let empty = temp_dir("empty");
        assert!(commands(&empty).is_empty());
        let _ = std::fs::remove_dir_all(&empty);
        assert!(suggest_tool_commands_for_dir(Path::new("Z:/definitely-not-exists-nexus")).is_empty());
    }

    /// 预填的 id 彼此不同（右键菜单/执行按 id 定位），JSON 可被前端解析
    #[test]
    fn ids_are_unique_and_serializable() {
        let dir = temp_dir("ids");
        std::fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"build":"x","test":"y","lint":"z"}}"#,
        )
        .unwrap();
        let list = suggest_tool_commands_for_dir(&dir);
        let mut ids: Vec<&str> = list.iter().map(|c| c.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), list.len());
        assert!(serde_json::to_string(&list).unwrap().contains("npm run build"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
