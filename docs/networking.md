# Hatch bridge networking

## Windows loopback on the Core API pipe

Running `hatch api pipe` also opens a persistent WSL channel for fixed IPv4 loopback TCP publications. A private socket per published port connects the Windows listener to the container network. The tunnel uses only ports announced by the local worker. Existing Windows listeners are left in place. UDP, IPv6 and older workers continue to use normal WSL forwarding. Set `HATCH_DISABLE_PORT_RELAY=1` before starting the pipe to disable the channel.

The channel supports up to 256 publications and 128 concurrent connections. After a tunnel failure WSL forwarding remains available. Restart the pipe to restore the direct channel. For successive CLI connections the API pipe also keeps one unused WSL relay ready for up to ten seconds. Client streams remain separate.

Use a bridge for independent Linux network namespaces. Each bridge lives inside a separate WSL network namespace. Published services bind only to loopback in the distribution. On Windows, localhost forwarding depends on WSL configuration. In particular, forwarding UDP or IPv6 from Windows is not guaranteed. The example commands run inside WSL or through the Windows Hatch CLI.

## Dual-stack services

```sh
hatch network create --driver bridge --ipv6 --subnet 10.89.17.0/24 core-app
hatch run -d --network core-app --name core-web -p 8080:80 -p '[::1]:8080:80' my-web:1
hatch network inspect core-app
hatch inspect core-web
hatch port core-web
```

Each IPv6-enabled bridge uses a private /64 derived from its IPv4 subnet. In this example 10.89.17.2 gets `fd89:6861:7463:11::2`. Neighbors on the same bridge can use either address. Containers only discover Compose peers on shared networks. Network inspection shows IPAM prefixes. Container inspection includes per-link IPv4 and IPv6 addresses under `NetworkSettings.Networks`.

## Publishing ports

A mapping takes an optional loopback address, a host port, a container port and an optional protocol. Defaults are 127.0.0.1 and TCP. The guest application must listen on the corresponding loopback address or a wildcard of that family. IPv6 loopback forwarding does not require an IPv6 bridge address.

```yaml
services:
  dns:
    image: example.org/team/dns:1
    ports:
      - "1053:53/tcp"
      - "1053:53/udp"
      - "[::1]:1053:53/tcp"
      - "[::1]:1053:53/udp"
networks:
  default:
    enable_ipv6: true
    internal: true
```

One host port can be used once per address and protocol. A TCP listener permits 128 concurrent relays. Each UDP listener keeps up to 128 client mappings. A mapping expires after approximately 30 seconds without client traffic. UDP messages retain datagram boundaries. UDP packets are never retried. Published traffic does not require outbound access. The HTTP wake-up gateway is separate from published ports.

## Outbound access

```sh
hatch network create --driver outbound --ipv6 --udp core-internet
```

An outbound network enables public IPv4 TCP and the DNS relay. Add `--ipv6` to allow public IPv6 TCP. Add `--udp` for public UDP destinations. To relay IPv6 UDP, enable both options on the same outbound network. All processes in the container share the namespace. Attaching an outbound network gives the whole workload outbound access. Compose accepts `internal: false`, `enable_ipv6: true` and `x-hatch-udp: true` under a network definition. Base services remain internal by default.

TCP redirection requires iptables in the worker distribution and ip6tables for IPv6. UDP egress needs a working `/dev/net/tun` in WSL. The worker opens a temporary interface inside the endpoint namespace only. It opens ordinary connected sockets in the distribution for permitted destinations. Up to 64 UDP flows share the outbound relay. They expire after 30 idle seconds. Fragmented packets, IPv4 options and IPv6 extension headers are unsupported. Host connectivity determines whether an external destination is reachable.

## Integration checks

From the checkout in Ubuntu WSL, as root with BusyBox 1.37 in the local Core catalog, run the following. Set `HATCH_BIN` to an absolute worker path to select another build. The egress fixture uses test peers in a private namespace and requires no internet access.

```sh
bash scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-dualstack.sh
bash scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-egress.sh
```
