# Networking and gateway

Use a separate console session when changing an interface or a packet rule. A successful management operation can still interrupt connectivity. Use the exact peer public key or gateway rule ID when removing entries.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [gateway.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/gateway.rs), [network.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/network.rs).

## `katanactl network`

Network interface and WireGuard management.

```text
katanactl network [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`network list`](network.md#katanactl-network-list) | List network interfaces |
| [`network flight-recorder`](network.md#katanactl-network-flight-recorder) | Show eBPF flight recorder connection events |
| [`network set-dns`](network.md#katanactl-network-set-dns) | Set DNS nameservers |
| [`network wireguard`](network.md#katanactl-network-wireguard) | WireGuard management |

```bash
katanactl network --help
katanactl network help list
```

**Check:** The help screen lists the children and their usage. Check the current routes and DNS before changing resolution or peering. Use a console for recovery if the node loses its management route.

## `katanactl network list`

List network interfaces.

```text
katanactl network list [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl network list
```

**Check:** Verify interface name, MAC, MTU, state and addresses. Confirm the uplink has an address before testing image pulls.

## `katanactl network flight-recorder`

Show eBPF flight recorder connection events.

```text
katanactl network flight-recorder [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl network flight-recorder
```

**Check:** Inspect the returned connection events and destinations. An empty snapshot can be legitimate on an idle node. Reproduce the connection and retry.

## `katanactl network set-dns`

Set a temporary DNS override with the `os:admin` role. The override survives DHCP renewals and restarts of `katana-network`. Reapplying MachineConfig or rebooting clears it. For persistent DNS, configure `machine.network.nameservers` and `machine.network.search_domains`. The node uses DHCP nameservers when the configured list is empty.

```text
katanactl network set-dns [OPTIONS] <SERVERS>...
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SERVERS>...` | — | string list · positional | yes | — | One or more resolver addresses separated by spaces. |

```bash
katanactl network set-dns 192.0.2.53 192.0.2.54
```

**Check:** Expect the configured servers in order. Supply reachable addresses for your network. This replaces the resolver list and sends an empty search-domain list.

## `katanactl network wireguard`

WireGuard management.

```text
katanactl network wireguard [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`network wireguard status`](network.md#katanactl-network-wireguard-status) | Show WireGuard status |
| [`network wireguard add-peer`](network.md#katanactl-network-wireguard-add-peer) | Add a WireGuard peer |
| [`network wireguard remove-peer`](network.md#katanactl-network-wireguard-remove-peer) | Remove a WireGuard peer |

```bash
katanactl network wireguard --help
katanactl network wireguard help status
```

**Check:** The help screen lists the children and their usage. Inspect the tunnel and latest handshake before changing a peer. Use the remote public key as the peer identity. A configured tunnel can exist while its endpoint is unreachable.

## `katanactl network wireguard status`

Show WireGuard status.

```text
katanactl network wireguard status [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl network wireguard status
```

**Check:** Look for interface, public key, listen port and peer counters. Check the peer endpoint if the handshake or transfer counters remain idle.

## `katanactl network wireguard add-peer`

Add a WireGuard peer.

```text
katanactl network wireguard add-peer [OPTIONS] <PUBKEY> <ALLOWED_IPS>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<PUBKEY>` | — | string · positional | yes | — | Peer public key. |
| `<ALLOWED_IPS>` | — | string · positional | yes | — | Allowed IPs (CIDR) |
| `--endpoint <ENDPOINT>` | — | string | no | unset | Remote endpoint. |

```bash
katanactl network wireguard add-peer "${PEER_KEY:?set the peer public key}" 10.90.0.2/32 \
  --endpoint 192.0.2.22:51820
```

**Check:** Expect a peer-added acknowledgement. The request puts the supplied CIDR string in one allowed-IP entry. Verify route ownership before adding it.

## `katanactl network wireguard remove-peer`

Remove a WireGuard peer.

```text
katanactl network wireguard remove-peer [OPTIONS] <PUBKEY>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<PUBKEY>` | — | string · positional | yes | — | Peer public key. |

```bash
katanactl network wireguard remove-peer "${PEER_KEY:?set the peer public key}"
```

**Check:** Look for a removal message and verify the peer disappears. Removing the peer carrying your management connection can disconnect you.

## `katanactl gateway`

Gateway / eBPF firewall management.

```text
katanactl gateway [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`gateway rules`](network.md#katanactl-gateway-rules) | Gateway rule management |
| [`gateway bpf`](network.md#katanactl-gateway-bpf) | eBPF map inspection |
| [`gateway status`](network.md#katanactl-gateway-status) | Show gateway status |

```bash
katanactl gateway --help
katanactl gateway help rules
```

**Check:** The help screen lists the children and their usage. Review gateway status first, inspect the rules for one tenant and test a real connection. Use the packet counters to distinguish a policy drop from an application error.

## `katanactl gateway rules`

Gateway rule management.

```text
katanactl gateway rules [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`gateway rules list`](network.md#katanactl-gateway-rules-list) | List gateway rules |
| [`gateway rules add`](network.md#katanactl-gateway-rules-add) | Add a gateway rule from YAML |
| [`gateway rules remove`](network.md#katanactl-gateway-rules-remove) | Remove a gateway rule |

```bash
katanactl gateway rules --help
katanactl gateway rules help list
```

**Check:** The help screen lists the children and their usage. Save rule IDs before a change. Check priority order and verify the result from an allowed client and a blocked client. A matching rule already in the list can affect the test.

## `katanactl gateway rules list`

List gateway rules.

```text
katanactl gateway rules list [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | no | unset | Filter by tenant. |

```bash
katanactl gateway rules list --tenant demo
```

**Check:** Read the rule ID, tenant, direction, action, CIDRs, protocol and ports. Save the exact ID before changing a rule. Another tenant can have an equivalent rule.

## `katanactl gateway rules add`

Add a gateway rule from YAML.

```text
katanactl gateway rules add [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | Path to rule YAML file. |

```bash
katanactl gateway rules add --file ingress.yaml
```

**Check:** Save the returned rule ID. Use a single gateway-rule mapping with an explicit tenant. Standalone conversion supplies an empty fallback tenant. Confirm the live data plane separately using a test packet.

Save this single rule as `ingress.yaml` after adjusting the source CIDR. Use a lab tenant with a published TCP port 8080. This example admits a source subnet. Check the remaining rules to determine how the filter treats other traffic.

```yaml
tenant: demo
direction: ingress
action: allow
src_cidr: 192.0.2.0/24
proto: tcp
port_range: 8080
priority: 10
```

The [Stack rule fields](../STACK_SPEC.md#gatewayrules) also apply here. Test a fresh connection from the intended client and check the rule ID with the list command.

## `katanactl gateway rules remove`

Remove a gateway rule.

```text
katanactl gateway rules remove [OPTIONS] <ID>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<ID>` | — | string · positional | yes | — | Rule ID. |
| `--tenant <TENANT>` | — | string | no | unset | Tenant name. |

!!! warning "Changes state"
    Verify the rule disappears and retest traffic. The CLI sends only the ID, even if you pass `--tenant`. Review active clients before removing an allow rule.

```bash
katanactl gateway rules remove "${RULE_ID:?set the test rule ID}" --tenant demo
```

## `katanactl gateway bpf`

eBPF map inspection.

```text
katanactl gateway bpf [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`gateway bpf maps`](network.md#katanactl-gateway-bpf-maps) | Inspect a BPF map |

```bash
katanactl gateway bpf --help
katanactl gateway bpf help maps
```

**Check:** The help screen lists the children and their usage. Start from [gateway status](#katanactl-gateway-status). Kernel map inspection requires an available data plane and a valid map name. A blank map can be legitimate before traffic arrives.

## `katanactl gateway bpf maps`

Inspect a BPF map.

```text
katanactl gateway bpf maps [OPTIONS] --inspect <INSPECT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--inspect <INSPECT>` | — | string | yes | — | BPF map name. |

```bash
katanactl gateway bpf maps --inspect stats_map
```

**Check:** Look for KEY and VALUE pairs or an empty-map notice. The RPC requests up to 1,000 entries. Use a map supported by the node, with its exact spelling. Loaded programs and elevated access may be required.

## `katanactl gateway status`

Show gateway status.

```text
katanactl gateway status [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl gateway status
```

**Check:** Read gateway properties, rule count and dropped-packet counters. Record a baseline and compare it after sending a controlled test connection. A rule listing alone cannot establish enforcement.
