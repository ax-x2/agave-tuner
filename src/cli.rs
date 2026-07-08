use crate::{
    cpu::{parse_cpu_list, parse_ordered_cpu_list, parse_u32, parse_usize},
    tuner::{ColorMode, Options},
};

pub(crate) fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();

    let mut i = 1;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => {
                options.help = true;
                i += 1;
            }
            "--apply" => {
                options.apply = true;
                i += 1;
            }
            "--systemd" => {
                options.systemd = true;
                i += 1;
            }
            "--color" => {
                options.color = parse_color_mode(&take_value(args, &mut i, "--color")?)?;
            }
            "--iface" => {
                options.iface = Some(take_value(args, &mut i, "--iface")?);
            }
            "--poh-cpu" => {
                options.poh_cpu = Some(parse_usize(&take_value(args, &mut i, "--poh-cpu")?)?);
            }
            "--xdp-cpus" => {
                let value = take_value(args, &mut i, "--xdp-cpus")?;
                options.xdp_cpus = Some(parse_ordered_cpu_list(&value)?);
            }
            "--queue" => {
                options.queue = parse_u32(&take_value(args, &mut i, "--queue")?)?;
            }
            "--housekeeping-cpus" => {
                let value = take_value(args, &mut i, "--housekeeping-cpus")?;
                options.housekeeping = Some(parse_cpu_list(&value)?);
            }
            _ if arg.starts_with("--iface=") => {
                options.iface = Some(arg["--iface=".len()..].to_string());
                i += 1;
            }
            _ if arg.starts_with("--poh-cpu=") => {
                options.poh_cpu = Some(parse_usize(&arg["--poh-cpu=".len()..])?);
                i += 1;
            }
            _ if arg.starts_with("--xdp-cpus=") => {
                options.xdp_cpus = Some(parse_ordered_cpu_list(&arg["--xdp-cpus=".len()..])?);
                i += 1;
            }
            _ if arg.starts_with("--queue=") => {
                options.queue = parse_u32(&arg["--queue=".len()..])?;
                i += 1;
            }
            _ if arg.starts_with("--housekeeping-cpus=") => {
                options.housekeeping = Some(parse_cpu_list(&arg["--housekeeping-cpus=".len()..])?);
                i += 1;
            }
            _ if arg.starts_with("--color=") => {
                options.color = parse_color_mode(&arg["--color=".len()..])?;
                i += 1;
            }
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }

    Ok(options)
}

fn take_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    let value = args
        .get(*i + 1)
        .ok_or_else(|| format!("{flag} requires a value"))?;
    *i += 2;
    Ok(value.clone())
}

pub(crate) fn print_help() {
    println!(
        "agave-tuner - move NIC IRQ/RPS work off reserved validator CPUs\n\
\n\
Usage:\n\
  agave-tuner --xdp-cpus LIST --poh-cpu CPU [options]\n\
\n\
Required:\n\
  --xdp-cpus LIST               XDP worker CPUs, e.g. 1 or 1,3-4.\n\
  --poh-cpu CPU                 PoH CPU.\n\
\n\
Options:\n\
  --iface IFACE                 Validator/XDP NIC. Defaults to default-route interface.\n\
  --queue N                     First Agave XDP queue [default: 0].\n\
  --housekeeping-cpus LIST      CPUs allowed to receive NIC IRQ/RPS work.\n\
  --systemd                     Print startup oneshot unit.\n\
  --apply                       Write runtime IRQ/RPS/RFS settings and disable irqbalance.\n\
  --color auto|always|never     Control ANSI color output [default: auto].\n\
  -h, --help                    Show this help.\n\
\n\
Read-only mode prints exact commands. --apply writes /proc/irq and /sys/class/net settings."
    );
}

fn parse_color_mode(value: &str) -> Result<ColorMode, String> {
    match value {
        "always" => Ok(ColorMode::Always),
        "auto" => Ok(ColorMode::Auto),
        "never" => Ok(ColorMode::Never),
        _ => Err(format!(
            "invalid --color value {value:?}; expected auto, always, or never"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_color_modes() {
        assert_eq!(parse_color_mode("auto").unwrap(), ColorMode::Auto);
        assert_eq!(parse_color_mode("always").unwrap(), ColorMode::Always);
        assert_eq!(parse_color_mode("never").unwrap(), ColorMode::Never);
        assert!(parse_color_mode("sometimes").is_err());
    }
}
