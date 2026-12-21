use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
pub struct MappingConfig {
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub mappings: Vec<MappingRule>,
}

#[derive(Debug, Deserialize)]
pub struct MappingRule {
    pub alias: String,
    #[serde(default)]
    pub device_id: Option<String>,
    pub local_port: u16,
    pub target_host: String,
    pub target_port: u16,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRule {
    pub alias: String,
    pub device_id: String,
    pub local_port: u16,
    pub target_host: String,
    pub target_port: u16,
}

pub fn default_csv_path() -> PathBuf {
    if let Some(p) = std::env::var_os("UU_PORTMAP_CONFIG") {
        return PathBuf::from(p);
    }
    crate::config::base_dir().join("portmap.csv")
}

pub fn default_path() -> PathBuf {
    let csv = default_csv_path();
    if csv.exists() {
        return csv;
    }
    if std::env::var_os("UU_PORTMAP_CONFIG").is_none() {
        let json = csv.with_extension("json");
        if json.exists() {
            return json;
        }
    }
    csv
}

pub fn load(path: &Path) -> Result<Vec<ResolvedRule>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("Cannot read mapping config {}: {e}", path.display()))?;
    let is_json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        || raw.trim_start().starts_with('{');
    if is_json {
        parse_json(&raw)
    } else {
        parse_csv(&raw)
    }
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("Invalid enabled flag '{other}' (expected true/false)")),
    }
}

pub fn parse_csv(raw: &str) -> Result<Vec<ResolvedRule>, String> {
    let mut rules = Vec::new();
    for (idx, raw_line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols.len() >= 5
            && cols[0].eq_ignore_ascii_case("alias")
            && cols[1].eq_ignore_ascii_case("device_id")
        {
            continue;
        }
        if cols.len() != 5 && cols.len() != 6 {
            return Err(format!(
                "Line {line_no}: expected 5 or 6 comma-separated columns (alias,device_id,local_port,target_host,target_port[,enabled])"
            ));
        }
        let enabled = if cols.len() == 6 && !cols[5].is_empty() {
            parse_bool(cols[5]).map_err(|e| format!("Line {line_no}: {e}"))?
        } else {
            true
        };
        let local_port: u16 = cols[2]
            .parse()
            .map_err(|_| format!("Line {line_no}: invalid local_port '{}'", cols[2]))?;
        let target_port: u16 = cols[4]
            .parse()
            .map_err(|_| format!("Line {line_no}: invalid target_port '{}'", cols[4]))?;
        rules.push(MappingRule {
            alias: cols[0].to_owned(),
            device_id: Some(cols[1].to_owned()),
            local_port,
            target_host: cols[3].to_owned(),
            target_port,
            enabled,
        });
    }
    validate_rules(rules, None)
}

pub fn parse_json(raw: &str) -> Result<Vec<ResolvedRule>, String> {
    let cfg: MappingConfig =
        serde_json::from_str(raw).map_err(|e| format!("Invalid mapping config JSON: {e}"))?;
    let default_dev = cfg
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    validate_rules(cfg.mappings, default_dev)
}

fn validate_rules(
    mappings: Vec<MappingRule>,
    default_dev: Option<String>,
) -> Result<Vec<ResolvedRule>, String> {
    let mut aliases = HashSet::new();
    let mut local_ports = HashSet::new();
    let mut resolved = Vec::new();

    for (idx, rule) in mappings.into_iter().enumerate() {
        if !rule.enabled {
            continue;
        }
        let alias = rule.alias.trim().to_owned();
        if alias.is_empty() {
            return Err(format!("Mapping #{} is missing a non-empty 'alias'", idx + 1));
        }
        if !aliases.insert(alias.clone()) {
            return Err(format!("Duplicate mapping alias '{alias}'"));
        }
        let device_id = rule
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| default_dev.clone())
            .ok_or_else(|| format!("Mapping '{alias}' is missing 'device_id'"))?;
        let target_host = rule.target_host.trim().to_owned();
        if target_host.is_empty() || rule.target_port == 0 {
            return Err(format!("Mapping '{alias}' has invalid target_host or target_port"));
        }
        if rule.local_port != 0 && !local_ports.insert(rule.local_port) {
            return Err(format!(
                "Mapping '{alias}' duplicates local_port {}",
                rule.local_port
            ));
        }
        resolved.push(ResolvedRule {
            alias,
            device_id,
            local_port: rule.local_port,
            target_host,
            target_port: rule.target_port,
        });
    }

    if resolved.is_empty() {
        return Err("No enabled mappings found in config".into());
    }
    Ok(resolved)
}

pub fn group_by_device(rules: Vec<ResolvedRule>) -> BTreeMap<String, Vec<ResolvedRule>> {
    let mut grouped: BTreeMap<String, Vec<ResolvedRule>> = BTreeMap::new();
    for rule in rules {
        grouped.entry(rule.device_id.clone()).or_default().push(rule);
    }
    grouped
}

pub fn write_template(path: &Path) -> Result<(), String> {
    if path.exists() {
        return Err(format!("Config file already exists: {}", path.display()));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    }
    let template = "\
# alias,device_id,local_port,target_host,target_port[,enabled]
# Add one line per mapping rule; prefix with '#' to disable.
ssh,REPLACE_WITH_DEVICE_ID,2222,127.0.0.1,22
# web,REPLACE_WITH_DEVICE_ID,8080,127.0.0.1,80,false
";
    std::fs::write(path, template).map_err(|e| format!("Cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csv_with_comments_header_and_enabled_column() {
        let csv = "\
# comment line
alias,device_id,local_port,target_host,target_port,enabled
pc1-ssh, dev1, 2221, 127.0.0.1, 22
pc1-web, dev1, 8081, 127.0.0.1, 80, true
pc2-db,  dev2, 3306, 10.0.0.2,  3306, false
";
        let rules = parse_csv(csv).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].alias, "pc1-ssh");
        assert_eq!(rules[0].device_id, "dev1");
        assert_eq!(rules[0].local_port, 2221);
        assert_eq!(rules[1].alias, "pc1-web");
    }

    #[test]
    fn rejects_malformed_csv_lines() {
        assert!(parse_csv("only,four,cols,127.0.0.1\n").is_err());
        assert!(parse_csv("a,d,badport,127.0.0.1,22\n").is_err());
        assert!(parse_csv("a,d,2222,127.0.0.1,22,maybe\n").is_err());
    }

    #[test]
    fn parses_json_with_aliases_and_device_fallback() {
        let raw = r#"{
            "device_id": "dev-default",
            "mappings": [
                {"alias": "ssh", "local_port": 2222, "target_host": "127.0.0.1", "target_port": 22},
                {"alias": "db", "device_id": "dev-other", "local_port": 3306, "target_host": "10.0.0.5", "target_port": 3306},
                {"alias": "disabled", "local_port": 9999, "target_host": "127.0.0.1", "target_port": 9999, "enabled": false}
            ]
        }"#;
        let rules = parse_json(raw).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].alias, "ssh");
        assert_eq!(rules[0].device_id, "dev-default");
        assert_eq!(rules[1].alias, "db");
        assert_eq!(rules[1].device_id, "dev-other");
    }

    #[test]
    fn rejects_duplicate_alias_or_port_or_missing_alias() {
        let dup_alias = r#"{"device_id":"d","mappings":[
            {"alias":"a","local_port":1001,"target_host":"127.0.0.1","target_port":80},
            {"alias":"a","local_port":1002,"target_host":"127.0.0.1","target_port":81}
        ]}"#;
        assert!(parse_json(dup_alias).is_err());

        let dup_port = r#"{"device_id":"d","mappings":[
            {"alias":"a","local_port":1001,"target_host":"127.0.0.1","target_port":80},
            {"alias":"b","local_port":1001,"target_host":"127.0.0.1","target_port":81}
        ]}"#;
        assert!(parse_json(dup_port).is_err());

        let empty_alias = r#"{"device_id":"d","mappings":[
            {"alias":" ","local_port":1001,"target_host":"127.0.0.1","target_port":80}
        ]}"#;
        assert!(parse_json(empty_alias).is_err());
    }
}
