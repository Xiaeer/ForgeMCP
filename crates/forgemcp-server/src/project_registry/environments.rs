//! Built-in definitions ship with Core. The panel receives display metadata
//! only. Neither the project nor the registry supplies a script for an ID.
use anyhow::{Result, bail};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Definition {
    pub id: &'static str,
    title: &'static str,
    description: &'static str,
    directories: &'static str,
    note: &'static str,
    confirmation: &'static str,
    pub(super) dependencies: &'static [Dependency],
    signals: &'static [&'static str],
    #[serde(skip)]
    pub script: &'static str,
}

/// Only shipped definitions can suggest locations. Project markers are
/// existence checks and never supply directory names for grants.
#[derive(Serialize)]
pub(super) struct Dependency {
    pub(super) key: &'static str,
    label: &'static str,
    hints: &'static [&'static str],
    pub(super) markers: &'static [&'static str],
    path_parent: Option<&'static str>,
    pub(super) grants: &'static [&'static str],
}

pub(super) const CATALOG: &[Definition] = &[
    Definition {
        id: "android-gradle",
        signals: &[
            "gradlew.bat",
            "settings.gradle",
            "settings.gradle.kts",
            "android",
        ],
        dependencies: &[
            Dependency {
                key: "jdk",
                label: "JDK / JBR",
                hints: &[
                    "%JAVA_HOME%",
                    r"%ProgramFiles%\Android\Android Studio\jbr",
                    r"%ProgramFiles%\Java\*",
                    r"%ProgramFiles%\Eclipse Adoptium\*",
                    r"%ProgramFiles%\Microsoft\jdk-*",
                ],
                markers: &[r"bin\java.exe", r"bin\javac.exe", r"bin\jar.exe", "release"],
                path_parent: Some("bin"),
                grants: &[""],
            },
            Dependency {
                key: "sdk",
                label: "Android SDK",
                hints: &[
                    "%ANDROID_HOME%",
                    "%ANDROID_SDK_ROOT%",
                    r"%LOCALAPPDATA%\Android\Sdk",
                ],
                markers: &[r"build-tools\", r"platforms\"],
                path_parent: None,
                grants: &[""],
            },
            Dependency {
                key: "gradle",
                label: "Gradle 用户目录",
                hints: &["%GRADLE_USER_HOME%", r"%USERPROFILE%\.gradle"],
                markers: &[r"caches\modules-2\", r"wrapper\dists\"],
                path_parent: None,
                grants: &["caches", r"wrapper\dists"],
            },
        ],
        title: "Android Gradle",
        description: "在含 gradlew.bat 的目录启动写入型 Shell，自动配置离线构建。JDK 24 及以上会在沙箱内加载临时 Java agent 解析文件路径。",
        directories: r"JDK 根目录、Android SDK 根目录，以及 Gradle 用户目录下的 wrapper\dists 和 caches。已授权整个 Gradle 用户目录时无需重复添加。",
        note: "项目单独保存调试密钥，签名可能与旧 APK 不同。无需授权个人 .android 目录。",
        confirmation: "写入型 Shell 使用已授权的工具离线构建。JDK 24 及以上会加载临时 Java agent 处理路径解析，不修改已安装的 JDK。项目独立的调试密钥可能与原有 APK 的签名不同。",
        script: include_str!("../../../../scripts/windows/environments/android-gradle.ps1"),
    },
    Definition {
        id: "node-npm",
        title: "Node.js / npm",
        signals: &[
            "package.json",
            r"web\package.json",
            r"frontend\package.json",
        ],
        description: "在含 package.json 的目录启动写入型 Shell，使用已授权的 Node.js 和离线 npm 缓存。Vite 6.1 至 7 的常规生产构建使用 runner 加载 TypeScript 或 ESM 配置。",
        directories: "含 node.exe、npm.cmd 的安装目录和含 _cacache 的专用 npm 缓存目录。",
        note: "仅限离线安装。缺少锁文件指定的包时需另行准备缓存。请勿授权含凭据的目录。",
        confirmation: "npm 使用离线模式。Vite 构建兼容脚本通过 NODE_OPTIONS 在本次沙箱内加载。请核对只读缓存范围，确认其中没有私有数据。",
        dependencies: &[
            Dependency {
                key: "node",
                label: "Node.js",
                hints: &[r"%ProgramFiles%\nodejs", r"%LOCALAPPDATA%\Programs\nodejs"],
                markers: &["node.exe", "npm.cmd"],
                path_parent: Some(""),
                grants: &[""],
            },
            Dependency {
                key: "npm",
                label: "npm 离线缓存",
                hints: &["%NPM_CONFIG_CACHE%", r"%LOCALAPPDATA%\npm-cache"],
                markers: &[r"_cacache\"],
                path_parent: None,
                grants: &[""],
            },
        ],
        script: include_str!("../../../../scripts/windows/environments/node-npm.ps1"),
    },
    Definition {
        id: "go",
        title: "Go",
        signals: &["go.mod", "go.work", r"server\go.mod", r"backend\go.mod"],
        description: "在含 go.mod 或 go.work 的目录启动写入型 Shell，使用本地 Go 工具链离线编译和测试。",
        directories: r"Go 安装目录和 Go 模块缓存（GOMODCACHE）下的 cache\download 子目录。",
        note: "缺包时请在可信环境中用 go mod download 补齐缓存，并保留 go.sum。仅用标准库或已备齐 vendor 时可不授权缓存。",
        confirmation: "Go 工具链和模块下载缓存只读。缓存可能含私有模块源码，请核对授权范围。解压的模块和编译缓存由此项目单独保存。",
        dependencies: &[
            Dependency {
                key: "goroot",
                label: "Go 安装目录（GOROOT）",
                hints: &[
                    "%GOROOT%",
                    r"%ProgramFiles%\Go",
                    r"%LOCALAPPDATA%\Programs\Go",
                ],
                markers: &[r"bin\go.exe", "VERSION", r"src\runtime\", r"pkg\tool\"],
                path_parent: Some("bin"),
                grants: &[""],
            },
            Dependency {
                key: "gomodcache",
                label: "Go 模块缓存（GOMODCACHE）",
                hints: &[
                    "%GOMODCACHE%",
                    r"%GOPATH%\pkg\mod",
                    r"%USERPROFILE%\go\pkg\mod",
                ],
                markers: &[r"cache\download\"],
                path_parent: None,
                grants: &[r"cache\download"],
            },
        ],
        script: include_str!("../../../../scripts/windows/environments/go.ps1"),
    },
    Definition {
        id: "rust-cargo",
        title: "Rust / Cargo",
        signals: &["Cargo.toml", r"src-tauri\Cargo.toml", r"rust\Cargo.toml"],
        description: "在含 Cargo.toml 的目录启动写入型 Shell，直接使用所选的 Windows x64 MSVC 工具链离线构建。",
        directories: r"选择 rustc --print sysroot 对应的工具链目录和 Cargo 用户目录。仅申请工具链、registry\index 和 registry\cache 的只读权限。",
        note: "请核对项目要求的 Rust 版本。格式化和 Clippy 需要工具链已安装对应组件。无外部依赖或已使用 vendor 时可省略缓存。",
        confirmation: "所选工具链不经 rustup 切换版本。Cargo 索引和包缓存可能含私有依赖，将复制到本项目专属目录。请核对只读授权范围。",
        dependencies: &[
            Dependency {
                key: "rust",
                label: "Rust 工具链（含 Cargo）",
                hints: &[r"%RUSTUP_HOME%\toolchains\*"],
                markers: &[
                    r"bin\rustc.exe",
                    r"bin\cargo.exe",
                    r"lib\rustlib\x86_64-pc-windows-msvc\lib\",
                ],
                path_parent: Some("bin"),
                grants: &[""],
            },
            Dependency {
                key: "cargo",
                label: "Cargo 用户目录（CARGO_HOME）",
                hints: &["%CARGO_HOME%", r"%USERPROFILE%\.cargo"],
                markers: &[r"registry\index\", r"registry\cache\"],
                path_parent: None,
                grants: &[r"registry\index", r"registry\cache"],
            },
        ],
        script: include_str!("../../../../scripts/windows/environments/rust-cargo.ps1"),
    },
];

pub(super) fn optional_binding(id: &str, key: &str) -> bool {
    matches!((id, key), ("go", "gomodcache") | ("rust-cargo", "cargo"))
}

/// The helper receives the exact same shipped dependency data as local
/// management. Only definitions for active, bound environments are sent.
pub(crate) fn binding_definition(id: &str) -> Result<serde_json::Value> {
    let dependencies = lookup(id)?
        .dependencies
        .iter()
        .map(|dep| {
            (
                dep.key,
                serde_json::json!({
                    "markers": dep.markers,
                    "grants": dep.grants,
                    "optional": optional_binding(id, dep.key),
                }),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    Ok(serde_json::to_value(dependencies)?)
}

pub(super) fn validate_ids(ids: &str) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for id in ids.split(',') {
        lookup(id)?;
        if !seen.insert(id) {
            bail!("Duplicate build environment.");
        }
    }
    Ok(())
}

// Check $? inside the invoked script block. A successful invocation itself
// resets $? even when the final native process failed. A profile may return
// early when it does not apply to this cwd.
const CHECK_STEP: &str = "if (!$?) { throw 'Initialization failed' }";

pub(super) fn compose(ids: &str) -> Result<String> {
    validate_ids(ids)?;
    let mut result = String::new();
    for id in ids.split(',') {
        result.push_str("try { & {\n");
        if id == "android-gradle" {
            // Leave room for a custom step even with all four profiles.
            // Only this shipped Java file (no text blocks) is compacted.
            // Keep line breaks and never transform PowerShell or user text.
            const AGENT: &str =
                include_str!("../../../../scripts/windows/environments/MxcRealPath.java");
            result.push_str("$agentSource = @'\n");
            for line in AGENT.lines().map(str::trim) {
                if !line.is_empty() && !line.starts_with("//") {
                    result.push_str(line);
                    result.push('\n');
                }
            }
            result.push_str("'@\n");
        }
        result.push_str(lookup(id)?.script);
        result.push('\n');
        result.push_str(CHECK_STEP);
        result.push_str("\n} } catch { throw \"ForgeMCP setup ");
        result.push_str(id);
        result.push_str(": $($_.Exception.Message)\" }\n");
    }
    Ok(result)
}

pub(super) fn compose_custom(ids: &str, custom: &str) -> Result<String> {
    let mut result = if ids.is_empty() {
        String::new()
    } else {
        compose(ids)?
    };
    // Compile the reviewed snapshot inside the error boundary, not as part
    // of the surrounding program. A literal here-string preserves UTF-8
    // size for ordinary scripts. If a closing delimiter could be present,
    // encode the snapshot instead of risking a premature termination.
    result.push_str("try { $customSetup = [ScriptBlock]::Create(");
    if ["'@", "‘@", "’@", "‚@", "‛@"]
        .iter()
        .any(|delimiter| custom.contains(*delimiter))
    {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        result.push_str("[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('");
        result.push_str(&STANDARD.encode(custom));
        result.push_str("'))");
    } else {
        result.push_str("@'\n");
        result.push_str(custom);
        result.push_str("\n'@");
    }
    // Parse exceptions can include arbitrary source lines. Report the step
    // without returning the snapshot in the command's error stream.
    result.push_str(" + [Environment]::NewLine + '");
    result.push_str(&CHECK_STEP.replace('\'', "''"));
    result.push_str("') } catch { throw 'ForgeMCP setup custom: invalid PowerShell syntax' }\n");
    result.push_str("try { & $customSetup } catch { throw \"ForgeMCP setup custom: $($_.Exception.Message)\" }\n");
    Ok(result)
}

pub(super) fn lookup(id: &str) -> Result<&'static Definition> {
    let Some(definition) = CATALOG.iter().find(|item| item.id == id) else {
        bail!("Unknown built-in tool environment. Choose a listed ID or a .ps1 file.");
    };
    Ok(definition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn catalog_ids_are_unique_and_only_metadata_is_public() {
        let mut ids = BTreeSet::from(["off", "custom", "power-shell"]);
        for item in CATALOG {
            assert!(ids.insert(item.id));
            assert!(item.id.starts_with(|c: char| c.is_ascii_lowercase()));
            assert!(
                item.id
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            );
            assert!(
                !item.script.trim().is_empty()
                    && item.script.len() <= super::super::MAX_SETUP_BYTES
            );
            assert!(!item.script.contains('\0'));
            let metadata = serde_json::to_value(item).unwrap();
            assert_eq!(metadata.as_object().unwrap().len(), 8);
            assert!(!item.dependencies.is_empty() && !item.signals.is_empty());
            for key in [
                "id",
                "title",
                "description",
                "directories",
                "note",
                "confirmation",
            ] {
                assert!(!metadata[key].as_str().unwrap().trim().is_empty());
            }
            assert!(metadata.get("script").is_none());
        }
        let all = CATALOG
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>()
            .join(",");
        let combined = compose(&all).unwrap();
        assert!(combined.contains("public final class MxcRealPath"));
        assert!(combined.len() <= super::super::MAX_SETUP_BYTES);
        let appended = compose_custom(&all, &format!("#{}", "中".repeat(170))).unwrap();
        assert!(appended.len() <= super::super::MAX_SETUP_BYTES);
        assert!(compose("android-gradle,android-gradle").is_err());
        assert!(compose("node-npm,unknown").is_err());
    }
}
