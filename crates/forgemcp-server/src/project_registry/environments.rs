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
    #[serde(skip)]
    pub script: &'static str,
}

pub(super) const CATALOG: &[Definition] = &[Definition {
    id: "android-gradle",
    title: "Android Gradle",
    description: "在含 gradlew.bat 的目录启动写入型 Shell，自动配置离线构建。JDK 24 及以上会在沙箱内加载临时 Java agent 解析文件路径。",
    directories: r"JDK 根目录、Android SDK 根目录，以及 Gradle 用户目录下的 wrapper\dists 和 caches。已授权整个 Gradle 用户目录时无需重复添加。",
    note: "项目单独保存调试密钥，签名可能与旧 APK 不同。无需授权个人 .android 目录。",
    confirmation: "写入型 Shell 使用已授权的工具离线构建。JDK 24 及以上会加载临时 Java agent 处理路径解析，不修改已安装的 JDK。项目独立的调试密钥可能与原有 APK 的签名不同。",
    script: concat!(
        "$agentSource = @'\n",
        include_str!("../../../../scripts/windows/environments/MxcRealPath.java"),
        "\n'@\n",
        include_str!("../../../../scripts/windows/environments/android-gradle.ps1")
    ),
}];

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
            assert_eq!(metadata.as_object().unwrap().len(), 6);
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
    }
}
