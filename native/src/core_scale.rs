//! Keep service labels stable while the scheduler works on individual instances.
//! # is deliberately forbidden in service names and never reaches a host name.
use super::*;
use project::Service;
pub(super) fn base(instance: &str) -> &str {
    instance.split_once('#').map_or(instance, |(s, _)| s)
}
pub(super) fn instance(name: &str, index: usize) -> String {
    if index == 1 {
        name.to_owned()
    } else {
        format!("{name}#{index}")
    }
}
pub(super) fn parse(scales: &mut BTreeMap<String, usize>, raw: &str) -> Result<()> {
    let (name, value) = raw
        .split_once('=')
        .context("Expected --scale SERVICE=COUNT")?;
    key(name)?;
    let count = value.parse::<usize>().context("Invalid replica count")?;
    ensure!(count <= 128, "At most 128 replicas");
    ensure!(!scales.contains_key(name), "Duplicate --scale {name}");
    scales.insert(name.to_owned(), count);
    Ok(())
}
fn duplicate(source: &Service, index: usize, volumes: &mut BTreeSet<String>) -> Result<Service> {
    let mut options = source.options.clone();
    let stem = options[1]
        .strip_suffix("-1")
        .context("Cannot scale a fixed name")?;
    options[1] = format!("{stem}-{index}");
    for &pos in &source.ephemeral {
        let (vol, rest) = options[pos]
            .split_once(':')
            .context("Expected anonymous volume")?;
        let name = format!("{vol}.replica-{index}");
        ensure!(volumes.insert(name.clone()), "Duplicate anonymous volume");
        options[pos] = format!("{name}:{rest}");
    }
    Ok(Service {
        options,
        command: source.command.clone(),
        deps: source.deps.clone(),
        conditions: source.conditions.clone(),
        image: source.image.clone(),
        build: None,
        mounted: source.mounted.clone(),
        file_mounts: source.file_mounts.clone(),
        isolated: source.isolated,
        watch: source.watch.clone(),
        replicas: None,
        fixed: false,
        ephemeral: vec![],
    })
}
pub(super) fn expand(
    plan: &mut Plan,
    groups: &BTreeSet<String>,
    overrides: &BTreeMap<String, usize>,
    record: &Value,
) -> Result<BTreeMap<String, usize>> {
    for service in overrides.keys() {
        ensure!(
            groups.contains(service),
            "Cannot scale unselected or unknown service {service}"
        );
    }
    let mut counts = BTreeMap::new();
    for (name, service) in &plan.services {
        let previous = record["replicas"][name].as_u64().map(|n| n as usize);
        let count = if groups.contains(name) {
            overrides
                .get(name)
                .copied()
                .or(service.replicas)
                .or(previous)
        } else {
            previous.or(service.replicas)
        }
        .unwrap_or(1);
        ensure!(count <= 128, "Too many replicas of {name}");
        ensure!(
            count <= 1 || !service.fixed,
            "Service {name} needs a unique name and no fixed port to scale"
        );
        counts.insert(name.clone(), count);
    }
    ensure!(
        counts.values().sum::<usize>() <= 128,
        "At most 128 service instances per project"
    );
    let mut names = BTreeSet::new();
    for name in std::mem::take(&mut plan.order) {
        let mut service = plan.services.remove(&name).unwrap();
        let count = counts[&name];
        if count == 0 {
            continue;
        }
        let old_conditions = std::mem::replace(&mut service.conditions, json!({}));
        for dep in std::mem::take(&mut service.deps) {
            ensure!(
                counts[&dep] != 0,
                "Service {name} depends on disabled service {dep}"
            );
            for index in 1..=counts[&dep] {
                let id = instance(&dep, index);
                if !old_conditions[&dep].is_null() {
                    service.conditions[&id] = old_conditions[&dep].clone();
                }
                service.deps.push(id);
            }
        }
        ensure!(
            names.insert(service.options[1].clone()),
            "Duplicate container name"
        );
        plan.order.push(name.clone());
        for index in 2..=count {
            let replica = duplicate(&service, index, &mut plan.volumes)?;
            ensure!(
                names.insert(replica.options[1].clone()),
                "Duplicate container name"
            );
            let id = instance(&name, index);
            plan.order.push(id.clone());
            plan.services.insert(id, replica);
        }
        plan.services.insert(name, service);
    }
    Ok(counts)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn project(raw: &str) -> Result<Plan> {
        project::plan(
            &[raw.to_string()],
            Some("demo"),
            Path::new("/tmp/demo"),
            &Env::new(),
            &[],
        )
    }
    #[test]
    fn replicas_expand_dependencies_and_isolate_volumes() -> Result<()> {
        let mut p = project(
            "services:\n  db: {image: a, deploy: {replicas: 2}, volumes: [/data]}\n  web: {image: b, depends_on: {db: {condition: service_healthy}}}",
        )?;
        let groups = p.select(&[])?;
        let counts = expand(
            &mut p,
            &groups,
            &BTreeMap::from([("web".into(), 2)]),
            &Value::Null,
        )?;
        assert_eq!(counts["db"], 2);
        assert_eq!(p.order, ["db", "db#2", "web", "web#2"]);
        assert_eq!(p.services["web#2"].deps, ["db", "db#2"]);
        assert_eq!(p.services["web#2"].conditions["db#2"], "service_healthy");
        assert_eq!(p.services["db#2"].options[1], "core-demo-db-2");
        assert_eq!(p.volumes.len(), 2);
        Ok(())
    }
    #[test]
    fn scale_down_and_reject_collisions() -> Result<()> {
        for raw in [
            "services: {a: {image: x, scale: 2, ports: ['8888:80']}}",
            "services: {a: {image: x, scale: 2, container_name: core-fixed}}",
            "services: {a: {image: x, scale: 0}, b: {image: y, depends_on: [a]}}",
        ] {
            let mut p = project(raw)?;
            let groups = p.select(&[])?;
            assert!(expand(&mut p, &groups, &BTreeMap::new(), &Value::Null).is_err());
        }
        let mut p = project("services: {a: {image: x}, b: {image: y}}")?;
        let mut scales = BTreeMap::new();
        parse(&mut scales, "a=0")?;
        assert!(parse(&mut scales, "a=1").is_err());
        let groups = p.select(&[])?;
        expand(&mut p, &groups, &scales, &json!({"replicas":{"b":2}}))?;
        assert_eq!(p.order, ["b", "b#2"]);
        Ok(())
    }
}
