//! update 的纯逻辑：版本解析和产物名。
//! 这两处错了不会立刻崩，而是让所有机器的 `pi-dock update` 白装、漏装或 404。

use pi_dock::update;

#[test]
fn version_text_is_the_last_field() {
    // update 用字符串相等判断"已是最新"，所以解析必须稳定。
    // Cargo 版本带 build metadata（cargo 不收四段版本号），--version 输出 "pi-dock 0.1.2+31"。
    assert_eq!(update::parse_version("pi-dock 0.1.2+31").as_deref(), Some("0.1.2+31"));
    assert_eq!(update::parse_version("pi-dock 0.1.2\n").as_deref(), Some("0.1.2"));
    assert_eq!(update::parse_version("pi-dock"), None, "只有程序名不该被当成版本号");
    assert_eq!(update::parse_version(""), None);
}

#[test]
fn release_asset_name_is_the_one_release_ships() {
    // 产物名必须和 scripts/release.sh 打的包名一致，否则 latest/download 永远 404。
    assert_eq!(update::ASSET, "pi-dock-x86_64-linux.tar.gz");
    assert_eq!(update::REPO, "nephen/pi-dock");
    let script = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/release.sh")).unwrap();
    assert!(script.contains(update::ASSET), "release.sh 里没有产出 {asset}", asset = update::ASSET);
}

#[test]
fn cargo_rejects_four_part_versions_so_we_use_build_metadata() {
    // 防回归：别再把 tag 的 v0.1.2.31 直接抄进 Cargo.toml，cargo 会 build 失败。
    let toml = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    let ver = toml.lines().find_map(|l| l.strip_prefix("version = ")).unwrap().trim_matches('"');
    let core = ver.split('+').next().unwrap();
    assert_eq!(core.matches('.').count(), 2, "Cargo 版本必须是三段 semver，实际 {ver}");
}
