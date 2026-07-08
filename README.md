# agave-tuner

`agave-tuner` moves normal NIC IRQ/RPS/RFS work away from validator CPUs reserved for PoH and agave XDP workers.

the tool is read-only by default. it prints the exact values and commands it would use. `--apply` writes runtime IRQ/RPS/RFS settings.

## usage

```bash
cargo run -- --xdp-cpus <XDP_CPUS> --poh-cpu <POH_CPU> [options]
```

example:

```bash
cargo run -- \
  --iface enp14s0 \
  --xdp-cpus 2,3 \
  --poh-cpu 8 \
  --queue 0 \
  --color never
```

this maps:

```text
rx-0 -> cpu2
rx-1 -> cpu3
```

options:

```text
--iface IFACE                 Validator/XDP NIC. Defaults to default-route interface.
--queue N                     First Agave XDP queue. Default: 0.
--housekeeping-cpus LIST      CPUs allowed to receive NIC IRQ/RPS work.
--systemd                     Print agave-tuner oneshot unit.
--apply                       Write runtime IRQ/RPS/RFS settings and disable irqbalance.
--color auto|always|never     Control ANSI color output.
```

## exit codes

```text
0  clean
1  warnings
2  failures or CLI/input error
```

warnings are expected on interfaces that do not expose MSI IRQs or enough RX queues.

## apply mode

read-only mode prints commands.

```bash
cargo run -- --iface enp14s0 --xdp-cpus 15 --poh-cpu 24 --queue 8
```

apply mode writes runtime settings:

```bash
sudo target/debug/agave-tuner \
  --iface enp14s0 \
  --xdp-cpus 15 \
  --poh-cpu 24 \
  --queue 8 \
  --apply
```

`--apply` writes:

- `/proc/irq/<IRQ>/smp_affinity_list`
- `/sys/class/net/<IFACE>/queues/rx-<QUEUE>/rps_cpus`
- `/sys/class/net/<IFACE>/queues/rx-<QUEUE>/rps_flow_cnt`
- `systemctl disable --now irqbalance.service` when irqbalance is detected
- `systemctl mask irqbalance.service` when irqbalance is detected

## systemd

print systemd snippets:

```bash
cargo run -- \
  --iface enp14s0 \
  --xdp-cpus 15 \
  --poh-cpu 24 \
  --queue 8 \
  --systemd \
  --color never
```

the tool prints:

```text
/etc/systemd/system/agave-tuner.service
```

that oneshot runs before irqbalance and the validator services and applies the same runtime settings.

