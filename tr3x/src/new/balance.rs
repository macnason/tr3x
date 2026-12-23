//! T3's automatic environment choice for a new thread. See scripts/check-t3-balance.
use super::*;
use std::time::Duration;

pub(super) fn key(project: &Value) -> Option<&str> {
    project["repositoryIdentity"]["canonicalKey"]
        .as_str()
        .filter(|s| !s.is_empty())
}

// Nightly ranks always-on machines first, then weighted spare CPU times free RAM.
// Each RPC is fresh and the entire fan-out takes at most five seconds, inside
// T3's 15s freshness window (measured from receipt, not the remote clock).
fn rank(resources: &Value, weight: f64, always_on: bool) -> Option<(bool, f64)> {
    let cpu = resources["cpuUtilization"].as_f64()?;
    let cores = resources["cpuCount"].as_f64()?;
    let total = resources["totalMemoryBytes"].as_f64()?;
    let free = resources["availableMemoryBytes"].as_f64()? / total;
    if weight <= 0. || cpu >= 0.95 || cores <= 0. || total <= 0. || free <= 0.05 {
        return None;
    }
    Some((always_on, weight * cores * (1. - cpu) * free))
}

pub(super) struct Target {
    pub env: Arc<Env>,
    pub project: Value,
    pub plan: models::Plan,
    pub workspace: Workspace,
}

fn matching<'a>(projects: &'a [Value], repo: &str, current: Option<&str>) -> Option<&'a Value> {
    let mut matches = projects.iter().filter(|p| key(p) == Some(repo));
    if let Some(id) = current {
        return matches.find(|p| p["id"] == id);
    }
    // Two checkouts on a peer: don't guess which folder the user meant.
    let project = matches.next()?;
    matches.next().is_none().then_some(project)
}

pub(super) fn base_ref(refs: &[Value], explicit: Option<&str>) -> Option<String> {
    let branch = match explicit {
        Some(name) => refs.iter().find(|r| r["name"] == name),
        None => refs
            .iter()
            .find(|r| r["isDefault"] == true)
            .or_else(|| refs.iter().find(|r| r["current"] == true))
            .or(refs.first()),
    }?;
    Some(branch["name"].as_str()?.to_owned())
}

// Apply only to this candidate's private config, so model planning sees the
// same effective enabled flag as the provider check.
fn apply_override(config: &mut Value, project: &str, instance: &str) {
    if let Some(enabled) = config["settings"]["projectSettingsOverrides"][project]["providerInstances"][instance]["enabled"].as_bool()
        && let Some(p) = models::providers(config).iter().position(|p| p["instanceId"] == instance) {
        config["providers"][p]["enabled"] = json!(enabled);
    }
}

fn available(provider: &Value, driver: &Value) -> bool {
    provider["driver"] == *driver
        && models::enabled(provider)
        && provider["installed"] != false
        && provider["status"] != "error"
        && provider["auth"]["status"] != "unauthenticated"
        && provider["availability"] != "unavailable"
}

pub(super) async fn pick(
    mut machines: Vec<Arc<Env>>,
    current: &str,
    project: &Value,
    settings: &Settings,
    driver: &Value,
    weights: &Value,
    (workspace, explicit): (&Workspace, bool),
) -> Option<Target> {
    let repo = key(project)?;
    machines.sort_by_key(|m| (!m.is_local(), m.name().to_lowercase(), m.id().to_owned()));
    let probes = machines.into_iter().map(|env| async move {
        let weight = weights[env.id()].as_f64().unwrap_or(50.);
        if weight <= 0. {
            return None;
        }
        let probe = async {
            let (mut config, shell, resources) = tokio::try_join!(
                env.server_config(),
                env.shell(),
                env.call("server.getHostResources", json!({}))
            )
            .ok()?;
            let rank = rank(
                &resources,
                weight,
                config["environment"]["alwaysOn"] != false,
            )?;
            let id = (env.id() == current)
                .then(|| project["id"].as_str())
                .flatten();
            let project = matching(&shell.projects, repo, id)?.clone();
            apply_override(&mut config, project["id"].as_str()?, &settings.instance);
            let provider = settings.provider(&config)?;
            if !available(provider, driver) {
                return None;
            }
            settings.model_entry(&config)?;
            let (plan, _) =
                models::plan_new_thread(&config, project["id"].as_str()?, &settings.choice())
                    .ok()?;
            let mut workspace = workspace.clone();
            if let Workspace::Worktree { base_ref: name, .. } = &mut workspace {
                let root = project["workspaceRoot"].as_str()?;
                let mut input = json!({"cwd":root,"limit":100,"refKind":"local"});
                if explicit {
                    input["query"] = json!(name);
                    // A newly created branch can be missing from T3’s cached refs.
                    input["refresh"] = json!(true);
                }
                loop {
                    let result = env.call("vcs.listRefs", input.clone()).await.ok()?;
                    if let Some(branch) = base_ref(
                        result["refs"].as_array()?,
                        explicit.then_some(name.as_str()),
                    ) {
                        *name = branch;
                        break;
                    }
                    let next = result["nextCursor"].as_u64()?;
                    if next <= input["cursor"].as_u64().unwrap_or(0) {
                        return None;
                    }
                    input["refresh"] = json!(false);
                    input["cursor"] = json!(next);
                }
            }
            Some((
                rank,
                Target {
                    env,
                    project,
                    plan,
                    workspace,
                },
            ))
        };
        tokio::time::timeout(Duration::from_secs(5), probe)
            .await
            .ok()?
    });
    // Preserve candidate order on ties, independent of RPC completion order.
    futures_util::future::join_all(probes)
        .await
        .into_iter()
        .flatten()
        .reduce(|a, b| if b.0 > a.0 { b } else { a })
        .map(|(_, target)| target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_target_can_supply_the_worktree_base() {
        let refs = [
            json!({"name":"topic","current":true}),
            json!({"name":"main","isDefault":true}),
        ];
        assert_eq!(base_ref(&refs, None).as_deref(), Some("main"));
        assert_eq!(base_ref(&refs, Some("topic")).as_deref(), Some("topic"));
        assert_eq!(base_ref(&refs, Some("missing")), None);
    }

    #[test]
    fn project_override_wins_over_global_provider_setting() {
        let mut config = json!({"providers":[{"instanceId":"codex","enabled":true}],
            "settings":{"projectSettingsOverrides":{"p":{"providerInstances":{"codex":{"enabled":false}}}}}});
        apply_override(&mut config, "other", "codex");
        assert!(models::enabled(&config["providers"][0]));
        apply_override(&mut config, "p", "codex");
        assert!(!models::enabled(&config["providers"][0]));
    }

    #[test]
    fn nightly_capacity_and_cutoffs() {
        let sample = |cpu: Value, free: u64| json!({"cpuUtilization":cpu,"cpuCount":8,"totalMemoryBytes":100,"availableMemoryBytes":free});
        let r = sample(json!(0.25), 50);
        assert_eq!(rank(&r, 50., true), Some((true, 150.)));
        assert!(rank(&r, 1., true) > rank(&r, 100., false));
        assert!(rank(&r, 0., true).is_none());
        assert!(rank(&sample(Value::Null, 50), 50., true).is_none());
        assert!(rank(&sample(json!(0.95), 50), 50., true).is_none());
        assert!(rank(&sample(json!(0.94), 5), 50., true).is_none());
        assert!(rank(&sample(json!(0.94), 6), 50., true).is_some());
    }

    #[test]
    fn requires_the_same_repository_and_an_unambiguous_checkout() {
        let p =
            |id, repo| json!({"id":id,"title":"same","repositoryIdentity":{"canonicalKey":repo}});
        let projects = [p("1", "a"), p("2", "b"), p("3", "b")];
        assert_eq!(matching(&projects, "a", None), Some(&projects[0]));
        assert_eq!(matching(&projects, "b", None), None);
        assert_eq!(matching(&projects, "b", Some("3")), Some(&projects[2]));
        assert_eq!(matching(&projects, "c", None), None);
    }
}
