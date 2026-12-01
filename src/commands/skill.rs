//! `skill generate`: write an agent skill that catalogs every dashboard — SKILL.md, one index per folder and one
//! detail file per dashboard (variables, panel queries). Hand-written "use for" / notes come from usage.toml.

use crate::cli::SkillGenerateArgs;
use crate::client::models::SearchHit;
use crate::client::GrafanaClient;
use crate::commands::init::slugify;
use crate::commands::panel::extract_panels;
use crate::config::{config_dir, ResolvedConfig};
use crate::error::Result;
use futures::stream::{self, StreamExt};
use owo_colors::OwoColorize;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

const QUERY_MAX: usize = 300;
const VAR_MAX: usize = 120;

#[derive(Debug, Default, Deserialize)]
pub struct UsageFile {
    #[serde(default)]
    pub dashboards: BTreeMap<String, UsageNote>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct UsageNote {
    #[serde(default)]
    pub use_for: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug)]
pub struct DashDoc {
    pub uid: String,
    pub title: String,
    pub folder: String,
    pub url: String,
    pub tags: Vec<String>,
    pub description: String,
    pub vars: Vec<(String, String)>,
    pub panels: Vec<PanelDoc>,
}

#[derive(Debug)]
pub struct PanelDoc {
    pub id: i64,
    pub title: String,
    pub ptype: String,
    pub datasource: String,
    pub query: Option<String>,
    pub more_queries: usize,
}

pub async fn run(cfg: &ResolvedConfig, args: &SkillGenerateArgs) -> Result<()> {
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| config_dir().join("skills").join(&args.name));
    let usage_path = args.usage.clone().unwrap_or_else(|| out.join("usage.toml"));
    let usage = load_usage(&usage_path)?;

    let client = GrafanaClient::new(cfg)?;
    eprintln!("{} searching dashboards...", "→".cyan());
    let hits = client.search_dashboards(None).await?;
    let hits = exclude_folders(hits, &args.exclude_folder);
    let ds_list = client.list_datasources().await?;
    let ds: BTreeMap<String, String> = ds_list
        .iter()
        .map(|d| (d.uid.clone(), d.name.clone()))
        .collect();
    let ds_types: Vec<(String, String, String)> = ds_list
        .into_iter()
        .map(|d| (d.name, d.kind, d.uid))
        .collect();

    eprintln!(
        "{} fetching {} dashboards (concurrency={})...",
        "→".cyan(),
        hits.len(),
        args.concurrency
    );
    let client = &client;
    let fetched: Vec<(SearchHit, Result<Value>)> = stream::iter(hits)
        .map(|h| async move {
            let r = client.get_dashboard(&h.uid).await.map(|e| e.dashboard);
            (h, r)
        })
        .buffer_unordered(args.concurrency.max(1))
        .collect()
        .await;

    let mut docs = Vec::with_capacity(fetched.len());
    for (hit, res) in fetched {
        match res {
            Ok(dash) => docs.push(summarize(&hit, &dash, &cfg.url, &ds)),
            Err(e) => eprintln!("  {} {}: {e}", "skip".yellow(), hit.uid),
        }
    }
    docs.sort_by(|a, b| (&a.folder, &a.title).cmp(&(&b.folder, &b.title)));

    let written = write_skill(
        &out,
        &args.name,
        &cfg.url,
        &docs,
        &ds_types,
        &usage,
        args.max_panels,
    )?;
    let unnoted = docs
        .iter()
        .filter(|d| !usage.dashboards.contains_key(&d.uid))
        .count();
    println!(
        "{} wrote {} ({} dashboards, {} reference files; {} without usage notes in {})",
        "✓".green(),
        out.display(),
        docs.len(),
        written,
        unnoted,
        usage_path.display()
    );
    Ok(())
}

fn exclude_folders(hits: Vec<SearchHit>, exclude: &[String]) -> Vec<SearchHit> {
    let exclude: Vec<String> = exclude.iter().map(|e| e.to_lowercase()).collect();
    hits.into_iter()
        .filter(|h| {
            let f = h
                .folder_title
                .as_deref()
                .unwrap_or("General")
                .to_lowercase();
            !exclude.iter().any(|e| f.contains(e.as_str()))
        })
        .collect()
}

pub fn load_usage(path: &Path) -> Result<UsageFile> {
    if !path.exists() {
        return Ok(UsageFile::default());
    }
    Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
}

/// Writes SKILL.md, references/<folder>.md indexes and references/dashboards/<uid>.md (stale files are
/// removed; usage.toml is never touched). Returns the number of folder indexes.
pub fn write_skill(
    out: &Path,
    name: &str,
    base_url: &str,
    docs: &[DashDoc],
    datasources: &[(String, String, String)],
    usage: &UsageFile,
    max_panels: usize,
) -> Result<usize> {
    let refs = out.join("references");
    let per_dash = refs.join("dashboards");
    std::fs::create_dir_all(&per_dash)?;
    for dir in [&refs, &per_dash] {
        for e in std::fs::read_dir(dir)? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "md") {
                std::fs::remove_file(p)?;
            }
        }
    }
    let mut folders: BTreeMap<&str, Vec<&DashDoc>> = BTreeMap::new();
    for d in docs {
        folders.entry(&d.folder).or_default().push(d);
        std::fs::write(
            per_dash.join(format!("{}.md", uid_file(&d.uid))),
            render_dashboard(d, usage, max_panels),
        )?;
    }
    let mut index = Vec::new();
    let mut used = std::collections::BTreeSet::new();
    for (folder, ds) in &folders {
        // Distinct titles can share a slug ("Foo Bar", "foo-bar"); never let one index overwrite another.
        let base = folder_slug(folder);
        let mut file = format!("{base}.md");
        for n in 2.. {
            if used.insert(file.clone()) {
                break;
            }
            file = format!("{base}-{n}.md");
        }
        std::fs::write(refs.join(&file), render_index(folder, ds, usage))?;
        index.push((folder.to_string(), ds.len(), file));
    }
    std::fs::write(
        out.join("SKILL.md"),
        render_skill(name, base_url, docs.len(), &index, datasources),
    )?;
    Ok(index.len())
}

fn folder_slug(folder: &str) -> String {
    let s = slugify(folder);
    if s.is_empty() {
        "general".into()
    } else {
        s
    }
}

pub fn summarize(
    hit: &SearchHit,
    dash: &Value,
    base_url: &str,
    ds: &BTreeMap<String, String>,
) -> DashDoc {
    let list: &[Value] = dash
        .pointer("/templating/list")
        .and_then(|l| l.as_array())
        .map_or(&[], |l| l.as_slice());
    let vars = list.iter().filter_map(|v| var_doc(v, ds)).collect();
    // Datasource variables' saved choice, so `${DS}` panels name a real datasource.
    let ds_vars: BTreeMap<String, String> = list
        .iter()
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("datasource"))
        .filter_map(|v| Some((v.get("name")?.as_str()?.to_string(), ds_current(v, ds)?)))
        .collect();
    let panels = extract_panels(dash)
        .into_iter()
        .filter(|p| p.get("type").and_then(|t| t.as_str()) != Some("row"))
        .map(|p| {
            let mut d = panel_doc(p, ds);
            let var = d.datasource.trim_start_matches('$').trim_start_matches('{');
            let var = var.trim_end_matches('}');
            if d.datasource.starts_with('$') {
                if let Some(name) = ds_vars.get(var) {
                    d.datasource = format!("{name} via ${var}");
                }
            }
            d
        })
        .collect();
    DashDoc {
        uid: hit.uid.clone(),
        title: hit.title.clone(),
        folder: hit.folder_title.clone().unwrap_or_else(|| "General".into()),
        url: hit
            .url
            .as_ref()
            .map(|u| format!("{}{u}", base_url.trim_end_matches('/')))
            .unwrap_or_default(),
        tags: hit.tags.clone(),
        description: one_line(
            dash.get("description")
                .and_then(|d| d.as_str())
                .unwrap_or(""),
            QUERY_MAX,
        ),
        vars,
        panels,
    }
}

/// A variable's saved value as text: `a,b` for multi-value, `All` for the all option.
fn current_value(v: &Value) -> Option<String> {
    let c = v.get("current")?.get("value")?;
    let one = |x: &Value| match x.as_str() {
        Some("$__all") => Some("All".to_string()),
        Some(s) => Some(s.to_string()),
        None => (!x.is_null()).then(|| x.to_string()),
    };
    let s = match c {
        Value::Array(a) => a.iter().filter_map(one).collect::<Vec<_>>().join(","),
        x => one(x)?,
    };
    (!s.is_empty()).then_some(s)
}

/// A datasource variable's saved choice as `name (uid)`; the value may be a uid or a name.
fn ds_current(v: &Value, ds: &BTreeMap<String, String>) -> Option<String> {
    let cur = current_value(v)?;
    if let Some(name) = ds.get(&cur) {
        return Some(format!("{name} (`{cur}`)"));
    }
    match ds.iter().find(|(_, n)| **n == cur) {
        Some((uid, name)) => Some(format!("{name} (`{uid}`)")),
        None => Some(cur),
    }
}

fn var_doc(v: &Value, ds: &BTreeMap<String, String>) -> Option<(String, String)> {
    let name = v.get("name")?.as_str()?.to_string();
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let detail = match kind {
        "datasource" => v
            .get("query")
            .and_then(|q| q.as_str())
            .unwrap_or("")
            .to_string(),
        _ => match v.get("query") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(o)) => o
                .get("query")
                .and_then(|q| q.as_str())
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        },
    };
    let detail = one_line(&detail, VAR_MAX);
    let mut doc = if detail.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}: {detail}")
    };
    let default = if kind == "datasource" {
        ds_current(v, ds)
    } else {
        current_value(v).map(|c| format!("`{}`", one_line(&c, VAR_MAX).replace('`', "'")))
    };
    if let Some(d) = default {
        doc.push_str(&format!("; default {d}"));
    }
    Some((name, doc))
}

fn ds_ref(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Object(o) => o.get("uid").and_then(|u| u.as_str()).map(String::from),
        _ => None,
    }
}

fn target_query(t: &Value) -> Option<String> {
    for k in ["expr", "query", "rawSql"] {
        if let Some(s) = t
            .get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return Some(s.to_string());
        }
    }
    let metric = t.get("metricName").and_then(|v| v.as_str())?;
    Some(match t.get("namespace").and_then(|v| v.as_str()) {
        Some(ns) => format!("{ns}/{metric}"),
        None => metric.to_string(),
    })
}

fn panel_doc(p: &Value, ds: &BTreeMap<String, String>) -> PanelDoc {
    let targets: Vec<&Value> = p
        .get("targets")
        .and_then(|t| t.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let queries: Vec<String> = targets.iter().filter_map(|t| target_query(t)).collect();
    let ds_uid = ds_ref(p.get("datasource"))
        .filter(|s| s != "-- Mixed --")
        .or_else(|| targets.iter().find_map(|t| ds_ref(t.get("datasource"))));
    PanelDoc {
        id: p.get("id").and_then(|v| v.as_i64()).unwrap_or(-1),
        title: one_line(
            p.get("title").and_then(|v| v.as_str()).unwrap_or(""),
            VAR_MAX,
        ),
        ptype: p
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        datasource: ds_uid
            .map(|u| ds.get(&u).cloned().unwrap_or(u))
            .unwrap_or_default(),
        more_queries: queries.len().saturating_sub(1),
        query: queries.into_iter().next().map(|q| one_line(&q, QUERY_MAX)),
    }
}

fn one_line(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        s
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// Safe file stem for a dashboard uid.
fn uid_file(uid: &str) -> String {
    uid.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn usage_line(
    usage: &UsageFile,
    uid: &str,
    field: fn(&UsageNote) -> Option<&str>,
) -> Option<String> {
    usage
        .dashboards
        .get(uid)
        .and_then(field)
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
}

/// One row per dashboard: what to search before opening a dashboard file.
pub fn render_index(folder: &str, docs: &[&DashDoc], usage: &UsageFile) -> String {
    let mut s = format!(
        "# {folder}\n\n{} dashboards. Details: `dashboards/<uid>.md`.\n\n| Dashboard | uid | Tags | Use for | Panels |\n|---|---|---|---|---|\n",
        docs.len()
    );
    for d in docs {
        let use_for = usage_line(usage, &d.uid, |u| u.use_for.as_deref())
            .unwrap_or_else(|| d.description.clone());
        let _ = writeln!(
            s,
            "| {} | `{}` | {} | {} | {} |",
            cell(&d.title),
            d.uid,
            cell(&d.tags.join(", ")),
            cell(&one_line(&use_for, VAR_MAX)),
            d.panels.len()
        );
    }
    s
}

fn cell(s: &str) -> String {
    s.replace('|', "\\|")
}

pub fn render_dashboard(d: &DashDoc, usage: &UsageFile, max_panels: usize) -> String {
    let mut s = format!("# {}\n\nuid `{}` · folder {}", d.title, d.uid, d.folder);
    if !d.url.is_empty() {
        let _ = write!(s, " · [open]({})", d.url);
    }
    if !d.tags.is_empty() {
        let _ = write!(s, " · tags: {}", d.tags.join(", "));
    }
    s.push('\n');
    if !d.description.is_empty() {
        let _ = writeln!(s, "\n> {}", d.description);
    }
    if let Some(x) = usage_line(usage, &d.uid, |u| u.use_for.as_deref()) {
        let _ = writeln!(s, "\n**Use for:** {x}");
    }
    if let Some(x) = usage_line(usage, &d.uid, |u| u.notes.as_deref()) {
        let _ = writeln!(s, "\n**Notes:** {x}");
    }
    if !d.vars.is_empty() {
        let vars: Vec<String> = d
            .vars
            .iter()
            .map(|(n, k)| format!("`${n}` ({k})"))
            .collect();
        let _ = writeln!(s, "\nVariables: {}", vars.join(", "));
    }
    if !d.panels.is_empty() {
        s.push_str("\nPanels:\n");
        for p in d.panels.iter().take(max_panels) {
            let meta = [p.ptype.as_str(), p.datasource.as_str()]
                .into_iter()
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(s, "- [{}] {} ({meta})", p.id, p.title);
            if let Some(q) = &p.query {
                let _ = write!(s, ": `{}`", q.replace('`', "'"));
            }
            if p.more_queries > 0 {
                let _ = write!(s, " (+{} more)", p.more_queries);
            }
            s.push('\n');
        }
        if d.panels.len() > max_panels {
            let _ = writeln!(
                s,
                "- … {} more panels (get_dashboard_panel_queries uid `{}`)",
                d.panels.len() - max_panels,
                d.uid
            );
        }
    }
    s
}

pub fn render_skill(
    name: &str,
    base_url: &str,
    total: usize,
    index: &[(String, usize, String)],
    datasources: &[(String, String, String)],
) -> String {
    let host = base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .trim_end_matches('/');
    let mut folder_names: Vec<&str> = index.iter().map(|(f, _, _)| f.as_str()).take(8).collect();
    if index.len() > 8 {
        folder_names.push("…");
    }
    let description = format!(
        "Catalog of the {total} Grafana dashboards at {host} (folders: {}). Use when asked which dashboard \
shows something, to investigate a service's metrics, logs or alerts, or to find the query behind a panel. \
Pair with the Grafana MCP tools.",
        folder_names.join(", ")
    );
    // JSON string escaping is valid YAML double-quoted scalar syntax.
    let mut s = format!(
        "---\nname: {name}\ndescription: {}\n---\n\n",
        serde_json::to_string(&description).unwrap_or_default()
    );
    let _ = write!(
        s,
        "# Grafana dashboards ({host})\n\n\
Generated by `grafana-cli skill generate`; regenerate instead of editing. Hand-written \"use for\" and notes \
live in `usage.toml` next to this file (`[dashboards.<uid>] use_for = \"…\"`, `notes = \"…\"`).\n\n\
## Workflow\n\n\
1. Find candidates: search `references/` for the service, metric or keyword (e.g. `grep -ril kafka references/`), \
or read a folder index below (one row per dashboard). Then read only the matching `references/dashboards/<uid>.md` \
(variables, panels, queries); never read whole folders.\n\
2. `get_dashboard_summary` / `get_dashboard_panel_queries` (uid) for the live layout and queries.\n\
3. Run queries with `query_prometheus` or `query_loki_logs`. Substitute `$variables` yourself: start from each \
variable's `default` in the dashboard file (the dashboard's saved choice) and change only what the user asked for \
(another environment, cluster or region); `list_prometheus_label_values` lists valid values. A panel datasource \
shown as `<name> (<uid>) via $VAR` is a datasource variable's saved choice: query that uid, never the literal \
`${{VAR}}`. Aggregate first (`count`, `sum`, `topk`) and fetch raw series only when needed.\n\
4. Give the user a link (`generate_deeplink`, or the catalog URL).\n\n\
Without the MCP server: `grafana-cli dashboards show <uid>`, `grafana-cli generate metric <uid> --panel <id>`.\n\n\
Read-only by default: do not create or change dashboards, alerts or silences unless the user asks.\n\n\
## Folders\n\n| Folder | Dashboards | Reference |\n|---|---|---|\n"
    );
    for (f, n, file) in index {
        let _ = writeln!(s, "| {} | {n} | `references/{file}` |", cell(f));
    }
    if !datasources.is_empty() {
        s.push_str("\n## Datasources\n\n| Name | Type | UID |\n|---|---|---|\n");
        for (n, k, u) in datasources {
            let _ = writeln!(s, "| {} | {} | `{u}` |", cell(n), cell(k));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hit(uid: &str, title: &str, folder: Option<&str>) -> SearchHit {
        SearchHit {
            uid: uid.into(),
            title: title.into(),
            kind: "dash-db".into(),
            tags: vec!["kafka".into()],
            folder_uid: folder.map(|_| "f1".into()),
            folder_title: folder.map(String::from),
            url: Some(format!("/d/{uid}/x")),
        }
    }

    fn dash() -> Value {
        json!({
            "description": "Consumer\n lag   overview",
            "templating": {"list": [
                {"name": "env", "type": "custom", "query": "staging,production",
                 "current": {"text": "production", "value": "production"}},
                {"name": "cluster", "type": "query", "query": {"query": "label_values(up, cluster)"},
                 "current": {"value": ["$__all"]}},
                {"name": "ds", "type": "datasource", "query": "prometheus",
                 "current": {"text": "prom-main", "value": "p1"}},
                {"name": "region", "type": "query", "query": "label_values(region)",
                 "current": {"value": ["us-east-1", "eu-west-1"]}}
            ]},
            "panels": [
                {"type": "row", "title": "Lag", "panels": [
                    {"id": 2, "type": "timeseries", "title": "Lag by group",
                     "datasource": {"uid": "p1", "type": "prometheus"},
                     "targets": [{"expr": "sum by (group)(lag{env=\"$env\"})"}, {"expr": "up"}]}
                ]},
                {"id": 3, "type": "stat", "title": "Errors", "datasource": "-- Mixed --",
                 "targets": [{"datasource": {"uid": "${ds}"}, "query": "{app=\"api\"} |= `error`"}]},
                {"id": 4, "type": "graph", "title": "CPU",
                 "targets": [{"namespace": "AWS/EC2", "metricName": "CPUUtilization"}]}
            ]
        })
    }

    #[test]
    fn summarize_extracts_vars_nested_panels_and_datasource_names() {
        let ds = BTreeMap::from([("p1".to_string(), "prom-main".to_string())]);
        let d = summarize(
            &hit("abc", "Kafka Lag", None),
            &dash(),
            "https://grafana.acme.dev/",
            &ds,
        );
        assert_eq!(d.folder, "General");
        assert_eq!(d.url, "https://grafana.acme.dev/d/abc/x");
        assert_eq!(d.description, "Consumer lag overview");
        assert_eq!(
            d.vars,
            vec![
                (
                    "env".into(),
                    "custom: staging,production; default `production`".into()
                ),
                (
                    "cluster".into(),
                    "query: label_values(up, cluster); default `All`".into()
                ),
                (
                    "ds".into(),
                    "datasource: prometheus; default prom-main (`p1`)".into()
                ),
                (
                    "region".into(),
                    "query: label_values(region); default `us-east-1,eu-west-1`".into()
                ),
            ]
        );
        let ids: Vec<i64> = d.panels.iter().map(|p| p.id).collect();
        assert_eq!(ids, [2, 3, 4], "rows are skipped, nested panels kept");
        assert_eq!(d.panels[0].datasource, "prom-main");
        assert_eq!(d.panels[0].more_queries, 1);
        assert_eq!(
            d.panels[1].datasource, "prom-main (`p1`) via $ds",
            "a datasource variable resolves to its saved datasource"
        );
        assert_eq!(d.panels[2].query.as_deref(), Some("AWS/EC2/CPUUtilization"));
    }

    #[test]
    fn render_dashboard_merges_usage_and_caps_panels() {
        let d = summarize(
            &hit("abc", "Kafka Lag", Some("Platform")),
            &dash(),
            "https://g",
            &BTreeMap::new(),
        );
        let usage: UsageFile = toml::from_str(
            "[dashboards.abc]\nuse_for = \"consumer lag spikes\"\nnotes = \"needs prod VPN\"\n",
        )
        .unwrap();
        let md = render_dashboard(&d, &usage, 2);
        assert!(md
            .starts_with("# Kafka Lag\n\nuid `abc` · folder Platform · [open](https://g/d/abc/x)"));
        assert!(md.contains("**Use for:** consumer lag spikes"));
        assert!(md.contains("**Notes:** needs prod VPN"));
        assert!(md.contains("`$env` (custom: staging,production; default `production`)"));
        assert!(md.contains(
            "- [2] Lag by group (timeseries, p1): `sum by (group)(lag{env=\"$env\"})` (+1 more)"
        ));
        assert!(
            md.contains("`{app=\"api\"} |= 'error'`"),
            "backticks in queries can't break inline code"
        );
        assert!(md.contains("… 1 more panels (get_dashboard_panel_queries uid `abc`)"));
        assert!(!md.contains("CPU"));
        let idx = render_index("Platform", &[&d], &usage);
        assert!(idx.contains("| Kafka Lag | `abc` | kafka | consumer lag spikes | 3 |"));
        let idx = render_index("Platform", &[&d], &UsageFile::default());
        assert!(
            idx.contains("| Consumer lag overview | 3 |"),
            "description fills in without usage notes"
        );
    }

    #[test]
    fn exclude_folder_matches_substring_case_insensitively() {
        let hits = vec![
            hit("a", "A", Some("Sandbox")),
            hit("b", "B", Some("Team X")),
            hit("c", "C", None),
        ];
        let kept: Vec<String> = exclude_folders(hits, &["sand".into(), "GENERAL".into()])
            .into_iter()
            .map(|h| h.uid)
            .collect();
        assert_eq!(kept, ["b"]);
    }

    #[test]
    fn write_skill_replaces_stale_references_and_keeps_usage() {
        let out = std::env::temp_dir().join(format!("gcli-skill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(out.join("references")).unwrap();
        std::fs::create_dir_all(out.join("references/dashboards")).unwrap();
        std::fs::write(out.join("references/old-folder.md"), "stale").unwrap();
        std::fs::write(out.join("references/dashboards/gone.md"), "stale").unwrap();
        std::fs::write(out.join("usage.toml"), "# mine").unwrap();
        let docs = [
            summarize(
                &hit("a", "A", Some("Team X")),
                &dash(),
                "https://g",
                &BTreeMap::new(),
            ),
            summarize(&hit("b", "B", None), &dash(), "https://g", &BTreeMap::new()),
        ];
        let ds = [(
            "prom-main".to_string(),
            "prometheus".to_string(),
            "p1".to_string(),
        )];
        let n = write_skill(
            &out,
            "grafana-dashboards",
            "https://grafana.acme.dev",
            &docs,
            &ds,
            &UsageFile::default(),
            40,
        )
        .unwrap();
        assert_eq!(n, 2);
        assert!(!out.join("references/old-folder.md").exists());
        assert!(!out.join("references/dashboards/gone.md").exists());
        assert!(out.join("references/dashboards/a.md").exists());
        assert!(out.join("references/dashboards/b.md").exists());
        assert!(out.join("references/team-x.md").exists());
        assert!(out.join("references/general.md").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("usage.toml")).unwrap(),
            "# mine"
        );
        let skill = std::fs::read_to_string(out.join("SKILL.md")).unwrap();
        assert!(skill.starts_with(
            "---\nname: grafana-dashboards\ndescription: \"Catalog of the 2 Grafana dashboards at grafana.acme.dev (folders: General, Team X)."
        ));
        assert!(skill.contains("| Team X | 1 | `references/team-x.md` |"));
        assert!(skill.contains("| prom-main | prometheus | `p1` |"));
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn folders_sharing_a_slug_get_separate_indexes() {
        let out = std::env::temp_dir().join(format!("gcli-skill-slug-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let g = BTreeMap::new();
        let docs = [
            summarize(&hit("a", "A", Some("Foo Bar")), &dash(), "https://g", &g),
            summarize(&hit("b", "B", Some("foo-bar")), &dash(), "https://g", &g),
            summarize(&hit("c", "C", Some("x|y")), &dash(), "https://g", &g),
        ];
        let n = write_skill(
            &out,
            "s",
            "https://g",
            &docs,
            &[],
            &UsageFile::default(),
            40,
        )
        .unwrap();
        assert_eq!(n, 3);
        let skill = std::fs::read_to_string(out.join("SKILL.md")).unwrap();
        assert!(skill.contains("| Foo Bar | 1 | `references/foo-bar.md` |"));
        assert!(skill.contains("| foo-bar | 1 | `references/foo-bar-2.md` |"));
        assert!(
            skill.contains("| x\\|y | 1 |"),
            "a pipe in a folder title can't split the row"
        );
        assert!(std::fs::read_to_string(out.join("references/foo-bar.md"))
            .unwrap()
            .starts_with("# Foo Bar"));
        assert!(std::fs::read_to_string(out.join("references/foo-bar-2.md"))
            .unwrap()
            .starts_with("# foo-bar"));
        std::fs::remove_dir_all(&out).unwrap();
    }
}
