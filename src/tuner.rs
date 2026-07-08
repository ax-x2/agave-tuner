use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    cli::{parse_options, print_help},
    cpu::{
        CpuList, CpuSet, expand_with_core_siblings, expand_with_core_siblings_at, format_cpu_list,
        format_cpu_sequence, format_hex_cpu_mask, parse_cpu_list, read_cpu_list_file,
    },
};

#[derive(Debug, Default)]
pub(crate) struct Options {
    pub(crate) apply: bool,
    pub(crate) iface: Option<String>,
    pub(crate) poh_cpu: Option<usize>,
    pub(crate) xdp_cpus: Option<CpuList>,
    pub(crate) queue: u32,
    pub(crate) housekeeping: Option<CpuSet>,
    pub(crate) systemd: bool,
    pub(crate) color: ColorMode,
    pub(crate) help: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ColorMode {
    Always,
    #[default]
    Auto,
    Never,
}

#[derive(Debug)]
struct Target {
    iface: String,
    poh_cpu: usize,
    xdp_cpus: CpuList,
    queue: u32,
    xdp_queue_bindings: Vec<XdpQueueBinding>,
    reserved_cpus: CpuSet,
    irq_cpus: CpuSet,
    nic_work_cpus: CpuSet,
    housekeeping_cpus: CpuSet,
    nic_numa_node: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct XdpQueueBinding {
    queue: u32,
    cpu: usize,
}

#[derive(Debug, Clone)]
struct IrqInfo {
    irq: u32,
    label: Option<String>,
    requested: Option<CpuSet>,
    effective: Option<CpuSet>,
    affinity_path: PathBuf,
}

#[derive(Debug)]
struct QueueInfo {
    name: String,
    rps_cpus: Option<String>,
    rps_flow_cnt: Option<String>,
    rps_cpus_path: PathBuf,
    rps_flow_cnt_path: Option<PathBuf>,
}

pub(crate) fn run(args: &[String]) -> Result<u8, String> {
    let options = parse_options(args)?;
    if options.help {
        print_help();
        return Ok(0);
    }
    let ui = Ui::new(options.color);

    let online = read_cpu_list_file("/sys/devices/system/cpu/online")?;
    let target = build_target(&options, &online)?;

    print_banner(&ui, options.apply);
    print_target(&ui, &target, &online);

    let mut report = Report::new(&ui);
    check_irqs(&mut report, &target, options.apply);
    check_queues(&mut report, &target, options.apply);
    check_irqbalance(&mut report, options.apply);
    print_rss_context(&ui, &target);
    if options.systemd {
        print_systemd_units(&ui, &target);
    }

    println!();
    print_summary(&ui, &report);

    if report.failures() > 0 {
        Ok(2)
    } else if report.warnings() > 0 {
        Ok(1)
    } else {
        Ok(0)
    }
}

fn build_target(options: &Options, online: &CpuSet) -> Result<Target, String> {
    build_target_at(options, online, None)
}

fn build_target_at(
    options: &Options,
    online: &CpuSet,
    cpu_sysfs_root: Option<&Path>,
) -> Result<Target, String> {
    let iface = options
        .iface
        .clone()
        .or_else(default_route_iface)
        .ok_or_else(|| "pass --iface; default-route interface could not be detected".to_string())?;
    let xdp_cpus = options
        .xdp_cpus
        .clone()
        .ok_or_else(|| "missing required --xdp-cpus".to_string())?;
    if xdp_cpus.is_empty() {
        return Err("--xdp-cpus must not be empty".to_string());
    }
    let poh_cpu = options
        .poh_cpu
        .ok_or_else(|| "missing required --poh-cpu".to_string())?;

    let xdp_cpu_set: CpuSet = xdp_cpus.iter().copied().collect();
    if xdp_cpu_set.len() != xdp_cpus.len() {
        let duplicates = duplicate_cpus(&xdp_cpus);
        return Err(format!(
            "--xdp-cpus contains duplicate CPUs: {}",
            format_cpu_list(&duplicates)
        ));
    }
    if xdp_cpu_set.contains(&poh_cpu) {
        return Err(format!("--poh-cpu {poh_cpu} overlaps --xdp-cpus"));
    }
    validate_cpu_list_online("--xdp-cpus", &xdp_cpus, online)?;
    validate_cpu_online("--poh-cpu", poh_cpu, online)?;

    let mut exact_reserved_cpus = xdp_cpu_set;
    exact_reserved_cpus.insert(poh_cpu);
    let reserved_cpus = match cpu_sysfs_root {
        Some(root) => expand_with_core_siblings_at(root, &exact_reserved_cpus)?,
        None => expand_with_core_siblings(&exact_reserved_cpus)?,
    };
    let xdp_queue_bindings = build_xdp_queue_bindings(options.queue, &xdp_cpus)?;

    let housekeeping_cpus = if let Some(housekeeping) = &options.housekeeping {
        validate_cpu_set_online("--housekeeping-cpus", housekeeping, online)?;
        housekeeping.clone()
    } else {
        online.difference(&reserved_cpus).copied().collect()
    };
    if housekeeping_cpus.is_empty() {
        return Err("no housekeeping CPUs remain after excluding reserved CPUs".to_string());
    }
    if !housekeeping_cpus.is_disjoint(&reserved_cpus) {
        let overlap: CpuSet = housekeeping_cpus
            .intersection(&reserved_cpus)
            .copied()
            .collect();
        return Err(format!(
            "housekeeping CPUs overlap reserved CPUs: {}",
            format_cpu_list(&overlap)
        ));
    }

    let nic_numa_node = iface_numa_node(&iface);
    let numa_cpus = nic_numa_node
        .and_then(node_cpus)
        .unwrap_or_else(|| online.clone());
    let numa_online_cpus: CpuSet = numa_cpus.intersection(online).copied().collect();
    let mut nic_work_cpus: CpuSet = numa_online_cpus
        .intersection(&housekeeping_cpus)
        .copied()
        .collect();
    nic_work_cpus = nic_work_cpus.difference(&reserved_cpus).copied().collect();
    if nic_work_cpus.is_empty() {
        return Err(format!(
            "no CPUs on the NIC NUMA node remain after excluding reserved CPUs; pass --housekeeping-cpus outside {}",
            format_cpu_list(&reserved_cpus)
        ));
    }

    Ok(Target {
        iface,
        poh_cpu,
        xdp_cpus,
        queue: options.queue,
        xdp_queue_bindings,
        reserved_cpus,
        irq_cpus: nic_work_cpus.clone(),
        nic_work_cpus,
        housekeeping_cpus,
        nic_numa_node,
    })
}

fn duplicate_cpus(cpus: &[usize]) -> CpuSet {
    let mut seen = CpuSet::new();
    let mut duplicates = CpuSet::new();
    for &cpu in cpus {
        if !seen.insert(cpu) {
            duplicates.insert(cpu);
        }
    }
    duplicates
}

fn validate_cpu_online(flag: &str, cpu: usize, online: &CpuSet) -> Result<(), String> {
    if online.contains(&cpu) {
        Ok(())
    } else {
        Err(format!("{flag} {cpu} is not online"))
    }
}

fn validate_cpu_list_online(flag: &str, cpus: &[usize], online: &CpuSet) -> Result<(), String> {
    let offline: CpuSet = cpus
        .iter()
        .copied()
        .filter(|cpu| !online.contains(cpu))
        .collect();
    validate_no_offline_cpus(flag, &offline)
}

fn validate_cpu_set_online(flag: &str, cpus: &CpuSet, online: &CpuSet) -> Result<(), String> {
    let offline: CpuSet = cpus.difference(online).copied().collect();
    validate_no_offline_cpus(flag, &offline)
}

fn validate_no_offline_cpus(flag: &str, offline: &CpuSet) -> Result<(), String> {
    if offline.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{flag} contains offline CPUs: {}",
            format_cpu_list(offline)
        ))
    }
}

fn build_xdp_queue_bindings(
    first_queue: u32,
    xdp_cpus: &[usize],
) -> Result<Vec<XdpQueueBinding>, String> {
    xdp_cpus
        .iter()
        .enumerate()
        .map(|(index, &cpu)| {
            let index = u32::try_from(index)
                .map_err(|_| "too many XDP CPUs to map onto u32 queue IDs".to_string())?;
            let queue = first_queue.checked_add(index).ok_or_else(|| {
                format!("XDP queue id overflow from first queue {first_queue} and index {index}")
            })?;
            Ok(XdpQueueBinding { queue, cpu })
        })
        .collect()
}

fn check_irqs(report: &mut Report, target: &Target, apply: bool) {
    report.ui.section("NIC IRQ Affinity");
    let irqs = read_iface_irqs(&target.iface);
    if irqs.is_empty() {
        report.warn(format!(
            "no MSI IRQs found at /sys/class/net/{}/device/msi_irqs",
            target.iface
        ));
        println!();
        return;
    }

    for irq in &irqs {
        let mut irq = irq.clone();
        if apply && irq.requested.as_ref() != Some(&target.irq_cpus) {
            report.ui.cmd(format!(
                "echo {} > {}",
                format_cpu_list(&target.irq_cpus),
                irq.affinity_path.display()
            ));
            apply_write(
                report,
                &irq.affinity_path,
                &format_cpu_list(&target.irq_cpus),
            );
            refresh_irq_affinity(&mut irq);
        }

        report_irq_state(report, target, &irq, apply);

        if !apply && irq.requested.as_ref() != Some(&target.irq_cpus) {
            report.ui.cmd(format!(
                "echo {} > {}",
                format_cpu_list(&target.irq_cpus),
                irq.affinity_path.display()
            ));
        }
    }
    println!();
}

fn report_irq_state(report: &mut Report, target: &Target, irq: &IrqInfo, apply: bool) {
    let label = irq.label.as_deref().unwrap_or("");
    match &irq.effective {
        Some(effective) if effective.is_disjoint(&target.reserved_cpus) => {
            if !apply && irq.requested.as_ref() != Some(&target.irq_cpus) {
                let requested = irq
                    .requested
                    .as_ref()
                    .map(format_cpu_list)
                    .unwrap_or_else(|| "<unreadable>".to_string());
                report.warn(format!(
                    "IRQ {} requested={requested}, effective={}; target requested affinity {} {}",
                    irq.irq,
                    format_cpu_list(effective),
                    format_cpu_list(&target.irq_cpus),
                    label
                ));
            } else {
                report.ok(format!(
                    "IRQ {} effective={} {}",
                    irq.irq,
                    format_cpu_list(effective),
                    label
                ));
            }
        }
        Some(effective) if apply => {
            report.fail(format!(
                "IRQ {} effective affinity {} still intersects reserved CPUs {} {}",
                irq.irq,
                format_cpu_list(effective),
                format_cpu_list(&target.reserved_cpus),
                label
            ));
        }
        Some(effective) => {
            report.fail(format!(
                "IRQ {} effective affinity {} intersects reserved CPUs {} {}",
                irq.irq,
                format_cpu_list(effective),
                format_cpu_list(&target.reserved_cpus),
                label
            ));
        }
        None => report.warn(format!(
            "IRQ {} has no readable effective_affinity_list",
            irq.irq
        )),
    }
}

fn refresh_irq_affinity(irq: &mut IrqInfo) {
    let base = PathBuf::from(format!("/proc/irq/{}", irq.irq));
    irq.requested =
        read_trim(base.join("smp_affinity_list")).and_then(|value| parse_cpu_list(&value).ok());
    irq.effective = read_trim(base.join("effective_affinity_list"))
        .and_then(|value| parse_cpu_list(&value).ok());
}

fn check_queues(report: &mut Report, target: &Target, apply: bool) {
    report.ui.section("XDP Queues");
    let desired_rps = format_hex_cpu_mask(&target.nic_work_cpus);
    for binding in &target.xdp_queue_bindings {
        check_one_queue(report, target, *binding, &desired_rps, apply);
    }
    println!();
}

fn check_one_queue(
    report: &mut Report,
    target: &Target,
    binding: XdpQueueBinding,
    desired_rps: &str,
    apply: bool,
) {
    let Some(mut queue) = read_rx_queue(&target.iface, binding.queue) else {
        report.warn(format!(
            "/sys/class/net/{}/queues/rx-{} does not exist; verify --queue and XDP CPU count",
            target.iface, binding.queue
        ));
        return;
    };

    let prefix = format!("{} -> XDP CPU {}", queue.name, binding.cpu);
    let current_rps = queue.rps_cpus.as_deref().unwrap_or("<unreadable>");
    if apply && !same_hex_mask(current_rps, desired_rps) {
        report.ui.cmd(format!(
            "echo {} > {}",
            desired_rps,
            queue.rps_cpus_path.display()
        ));
        apply_write(report, &queue.rps_cpus_path, desired_rps);
        if let Some(updated) = read_rx_queue(&target.iface, binding.queue) {
            queue = updated;
        }
    }

    report_queue_rps_state(report, target, &prefix, &queue, desired_rps, apply);

    if let (Some(path), Some(value)) = (&queue.rps_flow_cnt_path, &queue.rps_flow_cnt)
        && apply
        && value != "0"
    {
        report.ui.cmd(format!("echo 0 > {}", path.display()));
        apply_write(report, path, "0");
        if let Some(updated) = read_rx_queue(&target.iface, binding.queue) {
            queue = updated;
        }
    }

    report_queue_rfs_state(report, &prefix, &queue, apply);
}

fn report_queue_rps_state(
    report: &mut Report,
    target: &Target,
    prefix: &str,
    queue: &QueueInfo,
    desired_rps: &str,
    apply: bool,
) {
    let current_rps = queue.rps_cpus.as_deref().unwrap_or("<unreadable>");
    if same_hex_mask(current_rps, desired_rps) {
        report.ok(format!("{prefix} rps_cpus={current_rps}"));
    } else if apply {
        report.fail(format!(
            "{prefix} rps_cpus={current_rps}; expected mask {desired_rps} for target CPUs {}",
            format_cpu_list(&target.nic_work_cpus)
        ));
    } else {
        report.warn(format!(
            "{prefix} rps_cpus={current_rps}; target CPUs {} require mask {desired_rps}",
            format_cpu_list(&target.nic_work_cpus)
        ));
        report.ui.cmd(format!(
            "echo {} > {}",
            desired_rps,
            queue.rps_cpus_path.display()
        ));
    }
}

fn report_queue_rfs_state(report: &mut Report, prefix: &str, queue: &QueueInfo, apply: bool) {
    let (Some(path), Some(value)) = (&queue.rps_flow_cnt_path, &queue.rps_flow_cnt) else {
        return;
    };
    if value == "0" {
        report.ok(format!("{prefix} rps_flow_cnt=0"));
    } else if apply {
        report.fail(format!("{prefix} rps_flow_cnt={value}; expected 0"));
    } else {
        report.warn(format!(
            "{prefix} rps_flow_cnt={value}; set to 0 so RFS does not steer back to reserved CPUs"
        ));
        report.ui.cmd(format!("echo 0 > {}", path.display()));
    }
}

fn check_irqbalance(report: &mut Report, apply: bool) {
    report.ui.section("irqbalance");
    if !irqbalance_detected() {
        report.ok("irqbalance disabled or not detected");
        println!();
        return;
    }

    if apply {
        report.ui.cmd("systemctl disable --now irqbalance.service");
        report.ui.cmd("systemctl mask irqbalance.service");
        apply_systemctl(report, &["disable", "--now", "irqbalance.service"]);
        apply_systemctl(report, &["mask", "irqbalance.service"]);
        if irqbalance_detected() {
            report.fail("irqbalance still detected after disable/mask");
        } else {
            report.ok("irqbalance disabled or not detected");
        }
    } else {
        report.warn("irqbalance detected; disable it so it cannot rewrite NIC IRQ affinity");
        report
            .ui
            .cmd("sudo systemctl disable --now irqbalance.service");
        report.ui.cmd("sudo systemctl mask irqbalance.service");
    }
    println!();
}

fn print_rss_context(ui: &Ui, target: &Target) {
    ui.section("RSS / n-tuple Context");
    ui.kv("first XDP queue", target.queue.to_string());
    ui.kv("XDP queue map", format_xdp_queue_bindings(target));
    ui.cmd(format!("sudo ethtool -l {}", target.iface));
    ui.cmd(format!("sudo ethtool -x {}", target.iface));
    ui.cmd(format!("sudo ethtool -u {}", target.iface));
    if let Some(queue_count) = rx_queue_count(&target.iface) {
        ui.kv("RX queue count", queue_count.to_string());
        if let Some(command) = format_rss_weight_command(target, queue_count) {
            ui.cmd(command);
            println!(
                "{} use the weight command only if RSS still contains Agave XDP queues; verify with ethtool -x after applying",
                ui.paint(Tone::Info, "rss:")
            );
        } else {
            println!(
                "{} cannot build an RSS weight command; Agave XDP queues must be below the live RX queue count and at least one non-XDP queue must remain",
                ui.paint(Tone::Warn, "rss:")
            );
        }
    } else {
        println!(
            "{} could not read /sys/class/net/{}/queues; use ethtool -l to determine the live RX queue count",
            ui.paint(Tone::Warn, "rss:"),
            target.iface
        );
    }
    println!(
        "{} RSS indirection and n-tuple rules must not target Agave XDP queues; this tool moves their IRQ/RPS CPU work to {}",
        ui.paint(Tone::Info, "verify:"),
        format_cpu_list(&target.nic_work_cpus)
    );
    println!();
}

fn rx_queue_count(iface: &str) -> Option<usize> {
    rx_queue_count_at(Path::new("/sys/class/net"), iface)
}

fn rx_queue_count_at(net_sysfs_root: &Path, iface: &str) -> Option<usize> {
    let queues = net_sysfs_root.join(iface).join("queues");
    let mut max_queue = None;
    for entry in fs::read_dir(queues).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(queue) = name
            .strip_prefix("rx-")
            .and_then(|value| value.parse::<usize>().ok())
        else {
            continue;
        };
        max_queue = Some(max_queue.map_or(queue, |current: usize| current.max(queue)));
    }
    max_queue.map(|queue| queue + 1)
}

fn format_rss_weight_command(target: &Target, queue_count: usize) -> Option<String> {
    if queue_count == 0 {
        return None;
    }

    let mut weights = vec![1_u8; queue_count];
    for binding in &target.xdp_queue_bindings {
        let queue = usize::try_from(binding.queue).ok()?;
        let weight = weights.get_mut(queue)?;
        *weight = 0;
    }
    if weights.iter().all(|weight| *weight == 0) {
        return None;
    }

    Some(format!(
        "sudo ethtool -X {} weight {}",
        target.iface,
        weights
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    ))
}

fn print_systemd_units(ui: &Ui, target: &Target) {
    ui.section("systemd");
    println!("# /etc/systemd/system/agave-tuner.service");
    print!("{}", format_systemd_unit(target));
    println!();
}

fn format_systemd_unit(target: &Target) -> String {
    format!(
        "\
[Unit]
Description=Configure validator NIC IRQ/RPS affinity before irqbalance
DefaultDependencies=no
Before=irqbalance.service agave-validator.service
After=local-fs.target sysinit.target

[Service]
Type=oneshot
ExecStart=/usr/local/bin/agave-tuner --iface {} --xdp-cpus {} --poh-cpu {} --queue {} --housekeeping-cpus {} --apply

[Install]
WantedBy=multi-user.target
",
        target.iface,
        format_cpu_sequence(&target.xdp_cpus),
        target.poh_cpu,
        target.queue,
        format_cpu_list(&target.housekeeping_cpus)
    )
}

fn read_iface_irqs(iface: &str) -> Vec<IrqInfo> {
    let dir = format!("/sys/class/net/{iface}/device/msi_irqs");
    let mut irqs = Vec::new();
    let Ok(entries) = fs::read_dir(&dir) else {
        return irqs;
    };
    let labels = interrupt_labels();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(irq) = name.parse::<u32>() else {
            continue;
        };
        let base = PathBuf::from(format!("/proc/irq/{irq}"));
        let requested =
            read_trim(base.join("smp_affinity_list")).and_then(|value| parse_cpu_list(&value).ok());
        let effective = read_trim(base.join("effective_affinity_list"))
            .and_then(|value| parse_cpu_list(&value).ok());
        irqs.push(IrqInfo {
            irq,
            label: labels.get(&irq).cloned(),
            requested,
            effective,
            affinity_path: base.join("smp_affinity_list"),
        });
    }
    irqs.sort_by_key(|irq| irq.irq);
    irqs
}

fn interrupt_labels() -> BTreeMap<u32, String> {
    let mut labels = BTreeMap::new();
    let Some(contents) = read_trim("/proc/interrupts") else {
        return labels;
    };
    for line in contents.lines() {
        let trimmed = line.trim_start();
        let Some((irq_text, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let Ok(irq) = irq_text.trim().parse::<u32>() else {
            continue;
        };
        let label = rest
            .split_whitespace()
            .skip_while(|field| field.chars().all(|c| c.is_ascii_digit()))
            .collect::<Vec<_>>()
            .join(" ");
        if !label.is_empty() {
            labels.insert(irq, label);
        }
    }
    labels
}

fn read_rx_queue(iface: &str, queue: u32) -> Option<QueueInfo> {
    let path = PathBuf::from(format!("/sys/class/net/{iface}/queues/rx-{queue}"));
    if !path.exists() {
        return None;
    }
    let rps_cpus_path = path.join("rps_cpus");
    let rps_flow_cnt_path = path.join("rps_flow_cnt");
    Some(QueueInfo {
        name: format!("rx-{queue}"),
        rps_cpus: read_trim(&rps_cpus_path),
        rps_flow_cnt: read_trim(&rps_flow_cnt_path),
        rps_cpus_path,
        rps_flow_cnt_path: rps_flow_cnt_path.exists().then_some(rps_flow_cnt_path),
    })
}

fn iface_numa_node(iface: &str) -> Option<usize> {
    let value = read_trim(format!("/sys/class/net/{iface}/device/numa_node"))?;
    let node = value.parse::<isize>().ok()?;
    usize::try_from(node).ok()
}

fn node_cpus(node: usize) -> Option<CpuSet> {
    let value = read_trim(format!("/sys/devices/system/node/node{node}/cpulist"))?;
    parse_cpu_list(&value).ok()
}

fn default_route_iface() -> Option<String> {
    let contents = read_trim("/proc/net/route")?;
    for line in contents.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() > 3
            && fields[1] == "00000000"
            && let Ok(flags) = u16::from_str_radix(fields[3], 16)
            && flags & 0x1 != 0
        {
            return Some(fields[0].to_string());
        }
    }
    None
}

fn read_trim(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
}

fn process_named(name: &str) -> bool {
    let Ok(proc) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in proc.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if read_trim(format!("/proc/{pid}/comm")).is_some_and(|comm| comm == name) {
            return true;
        }
    }
    false
}

fn irqbalance_detected() -> bool {
    process_named("irqbalance") || systemd_enabled_status("irqbalance.service").unwrap_or(false)
}

fn systemd_enabled_status(unit: &str) -> Option<bool> {
    let output = Command::new("systemctl")
        .args(["is-enabled", unit])
        .output()
        .ok()?;
    parse_systemd_is_enabled(
        &String::from_utf8_lossy(&output.stdout),
        output.status.success(),
    )
}

fn parse_systemd_is_enabled(stdout: &str, success: bool) -> Option<bool> {
    match stdout.trim() {
        "disabled" | "masked" => Some(false),
        "" if !success => None,
        _ if success => Some(true),
        _ => None,
    }
}

fn format_xdp_queue_bindings(target: &Target) -> String {
    target
        .xdp_queue_bindings
        .iter()
        .map(|binding| format!("rx-{}->cpu{}", binding.queue, binding.cpu))
        .collect::<Vec<_>>()
        .join(", ")
}

fn same_hex_mask(left: &str, right: &str) -> bool {
    normalize_hex_mask(left) == normalize_hex_mask(right)
}

fn normalize_hex_mask(value: &str) -> String {
    let cleaned = value
        .trim()
        .chars()
        .filter(|c| *c != ',' && !c.is_whitespace())
        .collect::<String>()
        .trim_start_matches("0x")
        .trim_start_matches('0')
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        "0".to_string()
    } else {
        cleaned
    }
}

fn apply_write(report: &mut Report, path: &Path, value: &str) {
    match fs::write(path, value) {
        Ok(()) => report.ok(format!("applied: echo {value} > {}", path.display())),
        Err(err) => report.fail(format!("failed to write {}: {err}", path.display())),
    }
}

fn apply_systemctl(report: &mut Report, args: &[&str]) {
    match Command::new("systemctl").args(args).output() {
        Ok(output) if output.status.success() => {
            report.ok(format!("applied: systemctl {}", args.join(" ")));
        }
        Ok(output) => {
            let detail = command_output_detail(&output.stdout, &output.stderr);
            report.fail(format!("failed: systemctl {}{}", args.join(" "), detail));
        }
        Err(err) => report.fail(format!("failed to run systemctl {}: {err}", args.join(" "))),
    }
}

fn command_output_detail(stdout: &[u8], stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    if !stderr.is_empty() {
        return format!(": {stderr}");
    }
    let stdout = String::from_utf8_lossy(stdout).trim().to_string();
    if !stdout.is_empty() {
        return format!(": {stdout}");
    }
    String::new()
}

struct Report<'a> {
    ui: &'a Ui,
    failures: usize,
    warnings: usize,
}

impl<'a> Report<'a> {
    fn new(ui: &'a Ui) -> Self {
        Self {
            ui,
            failures: 0,
            warnings: 0,
        }
    }

    fn ok(&mut self, msg: impl AsRef<str>) {
        println!("{} {}", self.ui.badge("OK", Tone::Ok), msg.as_ref());
    }

    fn warn(&mut self, msg: impl AsRef<str>) {
        self.warnings += 1;
        println!("{} {}", self.ui.badge("WARN", Tone::Warn), msg.as_ref());
    }

    fn fail(&mut self, msg: impl AsRef<str>) {
        self.failures += 1;
        println!("{} {}", self.ui.badge("FAIL", Tone::Fail), msg.as_ref());
    }

    fn failures(&self) -> usize {
        self.failures
    }

    fn warnings(&self) -> usize {
        self.warnings
    }
}

#[derive(Debug, Clone, Copy)]
enum Tone {
    Title,
    Muted,
    Ok,
    Warn,
    Fail,
    Info,
    Command,
}

struct Ui {
    color: ColorMode,
}

impl Ui {
    fn new(color: ColorMode) -> Self {
        Self { color }
    }

    fn enabled(&self) -> bool {
        match self.color {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => {
                env::var_os("NO_COLOR").is_none()
                    && env::var("TERM").map_or(true, |term| term != "dumb")
                    && io::stdout().is_terminal()
            }
        }
    }

    fn paint(&self, tone: Tone, text: impl AsRef<str>) -> String {
        let text = text.as_ref();
        if !self.enabled() {
            return text.to_string();
        }
        let code = match tone {
            Tone::Title => "1;38;5;81",
            Tone::Muted => "2",
            Tone::Ok => "1;32",
            Tone::Warn => "1;33",
            Tone::Fail => "1;31",
            Tone::Info => "1;36",
            Tone::Command => "38;5;214",
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }

    fn badge(&self, text: &str, tone: Tone) -> String {
        self.paint(tone, format!("[{text:^4}]"))
    }

    fn section(&self, title: &str) {
        println!("{}", self.paint(Tone::Title, format!("== {title} ==")));
    }

    fn kv(&self, key: &str, value: impl AsRef<str>) {
        let label = format!("{key:<22}");
        println!("  {} {}", self.paint(Tone::Muted, label), value.as_ref());
    }

    fn cmd(&self, value: impl AsRef<str>) {
        println!("  {}", self.paint(Tone::Command, value.as_ref()));
    }
}

fn print_banner(ui: &Ui, apply: bool) {
    println!();
    println!(
        "{}",
        ui.paint(Tone::Title, "agave-tuner :: NIC IRQ/RPS tuner")
    );
    let mode = if apply {
        ui.paint(Tone::Warn, "apply mode")
    } else {
        ui.paint(Tone::Ok, "read-only mode")
    };
    println!("{} {mode}", ui.paint(Tone::Muted, "mode:"));
    println!();
}

fn print_target(ui: &Ui, target: &Target, online: &CpuSet) {
    ui.section("Target");
    ui.kv("online CPUs", format_cpu_list(online));
    ui.kv("interface", &target.iface);
    ui.kv(
        "NIC NUMA node",
        target
            .nic_numa_node
            .map(|node| node.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
    );
    ui.kv("first XDP queue", target.queue.to_string());
    ui.kv("XDP queue map", format_xdp_queue_bindings(target));
    ui.kv("PoH CPU", target.poh_cpu.to_string());
    ui.kv("XDP CPUs", format_cpu_sequence(&target.xdp_cpus));
    ui.kv("reserved CPUs", format_cpu_list(&target.reserved_cpus));
    ui.kv("IRQ target CPUs", format_cpu_list(&target.irq_cpus));
    ui.kv("NIC work CPUs", format_cpu_list(&target.nic_work_cpus));
    ui.kv(
        "housekeeping CPUs",
        format_cpu_list(&target.housekeeping_cpus),
    );
    println!();
}

fn print_summary(ui: &Ui, report: &Report) {
    let (tone, label) = if report.failures > 0 {
        (Tone::Fail, "action required")
    } else if report.warnings > 0 {
        (Tone::Warn, "review warnings")
    } else {
        (Tone::Ok, "clean")
    };
    println!("{}", ui.paint(Tone::Title, "== Result =="));
    println!(
        "{} {} failure(s), {} warning(s)",
        ui.badge(label, tone),
        report.failures,
        report.warnings
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{create_dir_all, write},
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    fn cpu_set(values: impl IntoIterator<Item = usize>) -> CpuSet {
        values.into_iter().collect()
    }

    fn temp_root(name: &str) -> PathBuf {
        let mut root = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        root.push(format!("agave-tuner-{name}-{nanos}"));
        create_dir_all(&root).unwrap();
        root
    }

    fn write_topology(root: &Path, cpu: usize, core_cpus: &str) {
        let topology = root.join(format!("cpu{cpu}")).join("topology");
        create_dir_all(&topology).unwrap();
        write(topology.join("core_cpus_list"), core_cpus).unwrap();
    }

    fn base_options() -> Options {
        Options {
            iface: Some("lo".to_string()),
            poh_cpu: Some(24),
            xdp_cpus: Some(vec![16, 15]),
            queue: 8,
            housekeeping: None,
            ..Options::default()
        }
    }

    fn base_target() -> Target {
        Target {
            iface: "enp3s0f0np0".to_string(),
            poh_cpu: 24,
            xdp_cpus: vec![2, 3],
            queue: 8,
            xdp_queue_bindings: vec![
                XdpQueueBinding { queue: 8, cpu: 2 },
                XdpQueueBinding { queue: 9, cpu: 3 },
            ],
            reserved_cpus: cpu_set([2, 3, 24]),
            irq_cpus: cpu_set([0, 1, 4, 5]),
            nic_work_cpus: cpu_set([0, 1, 4, 5]),
            housekeeping_cpus: cpu_set([0, 1, 4, 5]),
            nic_numa_node: Some(0),
        }
    }

    #[test]
    fn xdp_queue_bindings_are_sequential_from_first_queue() {
        let bindings = build_xdp_queue_bindings(8, &[16, 15]).unwrap();
        assert_eq!(
            bindings,
            vec![
                XdpQueueBinding { queue: 8, cpu: 16 },
                XdpQueueBinding { queue: 9, cpu: 15 },
            ]
        );
    }

    #[test]
    fn xdp_queue_bindings_reject_queue_id_overflow() {
        let err = build_xdp_queue_bindings(u32::MAX, &[15, 16]).unwrap_err();
        assert!(err.contains("overflow"));
    }

    #[test]
    fn target_preserves_xdp_cpu_order_for_queue_mapping() {
        let root = temp_root("target_preserves_xdp_cpu_order");
        write_topology(&root, 15, "15");
        write_topology(&root, 16, "16");
        write_topology(&root, 24, "24");
        let options = base_options();
        let online = cpu_set(0..32);
        let target = build_target_at(&options, &online, Some(&root)).unwrap();

        assert_eq!(target.xdp_cpus, vec![16, 15]);
        assert_eq!(target.reserved_cpus, cpu_set([15, 16, 24]));
        assert_eq!(
            target.xdp_queue_bindings,
            vec![
                XdpQueueBinding { queue: 8, cpu: 16 },
                XdpQueueBinding { queue: 9, cpu: 15 },
            ]
        );
    }

    #[test]
    fn target_expands_reserved_cpus_to_core_siblings() {
        let root = temp_root("target_expands_reserved_cpus");
        write_topology(&root, 15, "15");
        write_topology(&root, 16, "16,30");
        write_topology(&root, 24, "24-25");
        let options = base_options();
        let online = cpu_set(0..32);
        let target = build_target_at(&options, &online, Some(&root)).unwrap();

        assert_eq!(target.xdp_cpus, vec![16, 15]);
        assert_eq!(target.reserved_cpus, cpu_set([15, 16, 24, 25, 30]));
        assert!(!target.housekeeping_cpus.contains(&30));
        assert!(!target.nic_work_cpus.contains(&25));
    }

    #[test]
    fn target_rejects_duplicate_xdp_cpus() {
        let options = Options {
            xdp_cpus: Some(vec![16, 16]),
            ..base_options()
        };
        let err = build_target_at(&options, &cpu_set(0..32), Some(&temp_root("duplicate_xdp")))
            .unwrap_err();

        assert!(err.contains("duplicate"));
        assert!(err.contains("16"));
    }

    #[test]
    fn target_rejects_poh_cpu_inside_xdp_cpus() {
        let options = Options {
            poh_cpu: Some(16),
            xdp_cpus: Some(vec![16, 15]),
            ..base_options()
        };
        let err = build_target_at(
            &options,
            &cpu_set(0..32),
            Some(&temp_root("poh_xdp_overlap")),
        )
        .unwrap_err();

        assert!(err.contains("overlaps"));
    }

    #[test]
    fn target_rejects_offline_poh_and_xdp_cpus() {
        let options = Options {
            xdp_cpus: Some(vec![16, 99]),
            ..base_options()
        };
        let err = build_target_at(&options, &cpu_set(0..32), Some(&temp_root("offline_xdp")))
            .unwrap_err();
        assert!(err.contains("--xdp-cpus"));
        assert!(err.contains("99"));

        let options = Options {
            poh_cpu: Some(99),
            ..base_options()
        };
        let err = build_target_at(&options, &cpu_set(0..32), Some(&temp_root("offline_poh")))
            .unwrap_err();
        assert!(err.contains("--poh-cpu"));
        assert!(err.contains("99"));
    }

    #[test]
    fn target_rejects_offline_housekeeping_cpus() {
        let root = temp_root("offline_housekeeping");
        write_topology(&root, 15, "15");
        write_topology(&root, 16, "16");
        write_topology(&root, 24, "24");
        let options = Options {
            housekeeping: Some(cpu_set([0, 99])),
            ..base_options()
        };
        let err = build_target_at(&options, &cpu_set(0..32), Some(&root)).unwrap_err();

        assert!(err.contains("--housekeeping-cpus"));
        assert!(err.contains("99"));
    }

    #[test]
    fn read_only_irq_requested_mismatch_warns() {
        let ui = Ui::new(ColorMode::Never);
        let mut report = Report::new(&ui);
        let target = Target {
            reserved_cpus: cpu_set([24]),
            irq_cpus: cpu_set([0, 1]),
            ..base_target()
        };
        let irq = IrqInfo {
            irq: 42,
            label: Some("test".to_string()),
            requested: Some(cpu_set([0, 2])),
            effective: Some(cpu_set([0, 2])),
            affinity_path: PathBuf::from("/proc/irq/42/smp_affinity_list"),
        };

        report_irq_state(&mut report, &target, &irq, false);

        assert_eq!(report.warnings(), 1);
        assert_eq!(report.failures(), 0);
    }

    #[test]
    fn systemd_unit_is_plain_copy_paste_content() {
        let target = base_target();
        let unit = format_systemd_unit(&target);

        assert!(unit.starts_with("[Unit]\n"));
        assert!(!unit.lines().any(|line| line.starts_with(' ')));
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/agave-tuner --iface enp3s0f0np0 --xdp-cpus 2,3 --poh-cpu 24 --queue 8 --housekeeping-cpus 0-1,4-5 --apply"
        ));
    }

    #[test]
    fn rss_weight_command_excludes_xdp_queues() {
        let target = base_target();

        assert_eq!(
            format_rss_weight_command(&target, 12).unwrap(),
            "sudo ethtool -X enp3s0f0np0 weight 1 1 1 1 1 1 1 1 0 0 1 1"
        );
        assert!(format_rss_weight_command(&target, 9).is_none());
    }

    #[test]
    fn rss_weight_command_for_default_queue_zero() {
        let target = Target {
            iface: "enp3s0f0np0".to_string(),
            poh_cpu: 3,
            xdp_cpus: vec![2],
            queue: 0,
            xdp_queue_bindings: vec![XdpQueueBinding { queue: 0, cpu: 2 }],
            reserved_cpus: cpu_set([2, 3]),
            irq_cpus: cpu_set([0, 1, 4, 5]),
            nic_work_cpus: cpu_set([0, 1, 4, 5]),
            housekeeping_cpus: cpu_set([0, 1, 4, 5]),
            nic_numa_node: Some(0),
        };

        assert_eq!(
            format_rss_weight_command(&target, 12).unwrap(),
            "sudo ethtool -X enp3s0f0np0 weight 0 1 1 1 1 1 1 1 1 1 1 1"
        );
    }

    #[test]
    fn parses_systemd_disabled_statuses() {
        assert_eq!(parse_systemd_is_enabled("disabled\n", false), Some(false));
        assert_eq!(parse_systemd_is_enabled("masked\n", false), Some(false));
    }

    #[test]
    fn parses_systemd_enabled_statuses() {
        assert_eq!(parse_systemd_is_enabled("enabled\n", true), Some(true));
        assert_eq!(parse_systemd_is_enabled("static\n", true), Some(true));
    }

    #[test]
    fn inconclusive_systemd_status_falls_back() {
        assert_eq!(parse_systemd_is_enabled("", false), None);
        assert_eq!(parse_systemd_is_enabled("not-found\n", false), None);
    }
}
