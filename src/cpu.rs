use std::{collections::BTreeSet, fs, path::Path};

const CPU_SYSFS_PATH: &str = "/sys/devices/system/cpu";

pub(crate) type CpuSet = BTreeSet<usize>;
pub(crate) type CpuList = Vec<usize>;

pub(crate) fn read_cpu_list_file(path: impl AsRef<Path>) -> Result<CpuSet, String> {
    let path = path.as_ref();
    let value = fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    parse_cpu_list(value.trim())
}

pub(crate) fn parse_cpu_list(value: &str) -> Result<CpuSet, String> {
    Ok(parse_ordered_cpu_list(value)?.into_iter().collect())
}

pub(crate) fn expand_with_core_siblings(cpus: &CpuSet) -> Result<CpuSet, String> {
    expand_with_core_siblings_at(Path::new(CPU_SYSFS_PATH), cpus)
}

pub(crate) fn expand_with_core_siblings_at(root: &Path, cpus: &CpuSet) -> Result<CpuSet, String> {
    let mut expanded = CpuSet::new();
    for &cpu in cpus {
        expanded.extend(read_core_cpus(root, cpu)?);
    }
    Ok(expanded)
}

fn read_core_cpus(root: &Path, cpu: usize) -> Result<CpuSet, String> {
    let topology = root.join(format!("cpu{cpu}")).join("topology");
    let preferred = topology.join("core_cpus_list");
    match read_cpu_list_file(&preferred) {
        Ok(cpus) => Ok(cpus),
        Err(_) if is_not_found(&preferred) => {
            read_cpu_list_file(topology.join("thread_siblings_list"))
        }
        Err(err) => Err(err),
    }
}

fn is_not_found(path: &Path) -> bool {
    fs::metadata(path).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

pub(crate) fn parse_ordered_cpu_list(value: &str) -> Result<CpuList, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(CpuList::new());
    }

    let mut cpus = CpuList::new();
    for raw_part in value.split(',') {
        let part = raw_part.trim();
        if let Some((start, end)) = part.split_once('-') {
            let start = parse_usize(start)?;
            let end = parse_usize(end)?;
            if start > end {
                return Err(format!("invalid descending range {part}"));
            }
            for cpu in start..=end {
                cpus.push(cpu);
            }
        } else {
            cpus.push(parse_usize(part)?);
        }
    }
    Ok(cpus)
}

pub(crate) fn parse_u32(value: &str) -> Result<u32, String> {
    value
        .parse()
        .map_err(|err| format!("invalid integer {value:?}: {err}"))
}

pub(crate) fn parse_usize(value: &str) -> Result<usize, String> {
    let value = value.trim();
    value
        .parse()
        .map_err(|err| format!("invalid integer {value:?}: {err}"))
}

pub(crate) fn format_cpu_list(cpus: &CpuSet) -> String {
    if cpus.is_empty() {
        return "<empty>".to_string();
    }
    let values: Vec<usize> = cpus.iter().copied().collect();
    format_ranges(&values)
}

pub(crate) fn format_cpu_sequence(cpus: &[usize]) -> String {
    if cpus.is_empty() {
        return "<empty>".to_string();
    }
    cpus.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn format_ranges(values: &[usize]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < values.len() {
        let start = values[i];
        let mut end = start;
        i += 1;
        while i < values.len() && values[i] == end + 1 {
            end = values[i];
            i += 1;
        }
        if start == end {
            parts.push(start.to_string());
        } else {
            parts.push(format!("{start}-{end}"));
        }
    }
    parts.join(",")
}

pub(crate) fn format_hex_cpu_mask(cpus: &CpuSet) -> String {
    let Some(max_cpu) = cpus.iter().next_back().copied() else {
        return "0".to_string();
    };
    let nibbles = (max_cpu / 4) + 1;
    let mut chars = vec!['0'; nibbles];
    for cpu in cpus {
        let nibble_index = cpu / 4;
        let bit = cpu % 4;
        let value = chars[nibbles - 1 - nibble_index].to_digit(16).unwrap_or(0) | (1 << bit);
        chars[nibbles - 1 - nibble_index] = std::char::from_digit(value, 16).unwrap();
    }
    format_hex_chunks(&chars.into_iter().collect::<String>())
}

fn format_hex_chunks(hex: &str) -> String {
    let first_group = hex.len() % 8;
    let mut parts = Vec::new();
    let mut start = 0;
    if first_group != 0 {
        parts.push(&hex[..first_group]);
        start = first_group;
    }
    while start < hex.len() {
        parts.push(&hex[start..start + 8]);
        start += 8;
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{create_dir_all, write},
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn parse_and_format_cpu_lists() {
        let cpus = parse_cpu_list("0-2,4,7-8").unwrap();
        assert_eq!(format_cpu_list(&cpus), "0-2,4,7-8");
    }

    #[test]
    fn parse_matches_kernel_list_shape() {
        assert!(parse_cpu_list("").unwrap().is_empty());
        assert!(parse_cpu_list("0,,2").is_err());
        assert!(parse_cpu_list("all").is_err());
        assert!(parse_cpu_list("2-1").is_err());
    }

    #[test]
    fn parse_ordered_cpu_lists_preserves_input_order() {
        let cpus = parse_ordered_cpu_list("16,15,20-21").unwrap();
        assert_eq!(cpus, vec![16, 15, 20, 21]);
        assert_eq!(format_cpu_sequence(&cpus), "16,15,20,21");
    }

    #[test]
    fn format_rps_hex_masks() {
        let cpus = parse_cpu_list("0-1,4,8").unwrap();
        assert_eq!(format_hex_cpu_mask(&cpus), "113");

        let cpus = parse_cpu_list("5").unwrap();
        assert_eq!(format_hex_cpu_mask(&cpus), "20");

        assert_eq!(format_hex_cpu_mask(&CpuSet::new()), "0");
    }

    #[test]
    fn format_rps_hex_masks_in_kernel_chunks() {
        let cpus = parse_cpu_list("0-1,4-25,28-47").unwrap();
        assert_eq!(format_hex_cpu_mask(&cpus), "ffff,f3fffff3");

        let cpus = parse_cpu_list("33").unwrap();
        assert_eq!(format_hex_cpu_mask(&cpus), "2,00000000");
    }

    #[test]
    fn core_sibling_expansion_prefers_core_cpus_list() {
        let root = temp_root("prefers_core_cpus_list");
        write_topology(&root, 1, Some("1,17"), Some("1"));
        write_topology(&root, 24, Some("24"), Some("24,25"));

        let expanded = expand_with_core_siblings_at(&root, &parse_cpu_list("1,24").unwrap())
            .expect("expand siblings");

        assert_eq!(format_cpu_list(&expanded), "1,17,24");
    }

    #[test]
    fn core_sibling_expansion_falls_back_to_thread_siblings_list() {
        let root = temp_root("falls_back_to_thread_siblings_list");
        write_topology(&root, 1, None, Some("1,17"));

        let expanded =
            expand_with_core_siblings_at(&root, &parse_cpu_list("1").unwrap()).expect("expand");

        assert_eq!(format_cpu_list(&expanded), "1,17");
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

    fn write_topology(root: &Path, cpu: usize, core: Option<&str>, siblings: Option<&str>) {
        let topology = root.join(format!("cpu{cpu}")).join("topology");
        create_dir_all(&topology).unwrap();
        if let Some(value) = core {
            write(topology.join("core_cpus_list"), value).unwrap();
        }
        if let Some(value) = siblings {
            write(topology.join("thread_siblings_list"), value).unwrap();
        }
    }
}
