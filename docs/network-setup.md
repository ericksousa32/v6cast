# Network setup

The host listens on one UDP port: **47600** in the application and by default in the `host`
program (`--port` takes another). Viewers only open the connection, so only the host needs the
port open, in its firewall and, across the internet, in its router. The commands below use
`PORT` for it; they are examples, so check them against your own setup before running them.

A quick test of each hop, from the inside out: `view '[::1]:47600'` on the host's machine
(host and token), then a viewer on the same network, then one on another network (the router).

## Fedora (firewalld)

Open the UDP port in the zone that your network uses:

```bash
sudo firewall-cmd --get-default-zone
sudo firewall-cmd --permanent --add-port=PORT/udp
sudo firewall-cmd --reload
sudo firewall-cmd --list-ports
```

firewalld applies the rule to IPv4 and IPv6 traffic in the zone, so no IPv6-specific
option is needed. Check that the zone is the one your active connection uses
(`firewall-cmd --get-active-zones`).

## Windows Defender Firewall

Run PowerShell as administrator. Allow the v6cast program, or the UDP port:

```powershell
New-NetFirewallRule -DisplayName "v6cast (UDP PORT)" -Direction Inbound `
  -Protocol UDP -LocalPort PORT -Profile Private -Action Allow

# Or allow one program (the path is an example; use where you saved host.exe):
New-NetFirewallRule -DisplayName "v6cast host" -Direction Inbound `
  -Program "C:\path\to\host.exe" -Protocol UDP -Profile Private -Action Allow
```

Use the `Private` profile for home networks. Only use `Public` if you understand the risk.

If a viewer still cannot connect (it reports that the host did not answer):

- **A block rule for `host.exe`.** The first time `host.exe` listens, Windows asks whether to
  allow it. Closing or cancelling that prompt creates an inbound rule that blocks the program,
  and a block rule wins over any allow rule. List the rules and remove a `Block` one named
  `host.exe` (as administrator):

  ```powershell
  Get-NetFirewallRule -Direction Inbound | Where-Object { $_.DisplayName -like "*host*" -or $_.DisplayName -like "v6cast*" } | Format-Table DisplayName, Enabled, Action, Profile
  Remove-NetFirewallRule -DisplayName "host.exe"
  ```

- **The network is marked Public.** A rule with `-Profile Private` does not apply then. Check
  with `Get-NetConnectionProfile` (`NetworkCategory`), and either mark the network private
  (`Set-NetConnectionProfile -InterfaceAlias "Ethernet" -NetworkCategory Private`, with the
  alias that command showed) or create the rule with `-Profile Any`.
- **A test on the host itself.** `view.exe '[::1]:47600'` on the host's machine checks the host
  and the token without the network. If that works and a remote viewer does not, look at the
  router (below).
- **Ping is not a test.** Windows answers no IPv6 ping by default, and a router may let ping
  through while it blocks UDP. To make ping answer, allow ICMPv6 echo (as administrator):
  `New-NetFirewallRule -DisplayName "v6cast ping (ICMPv6 echo)" -Direction Inbound -Protocol ICMPv6 -IcmpType 128 -Profile Any -Action Allow`.

## Router (IPv6 inbound)

Viewers reach the host only if the router forwards inbound UDP to the host's global IPv6
address. Many routers block inbound IPv6 by default. In the router's firewall settings:

1. Find the host's global address, which `v6cast` publishes (or `ip -6 addr` on Linux,
   `ipconfig` on Windows, look for the address that is not `fe80::` or `fd…`/`fc…`).
2. Add an inbound rule that allows UDP `PORT` to that address.

The menu names depend on the router ("IPv6 firewall", "IPv6 security", "IPv6 pinhole",
"allow inbound IPv6 connections"), so follow its own documentation. Some routers supplied by an
internet provider offer no such setting; the provider can open it, or the modem can be put in
bridge mode behind a router of your own. This is the usual cause when a viewer on the same
machine connects and one on another network does not. A viewer needs nothing of this: it opens
the connection.

## IPv4 (a VPN or a local network)

Over the internet v6cast connects over IPv6: IPv4 goes through the router's NAT, often the
provider's CGNAT too, and does not reach a host without port forwarding. Where the viewer's
network has no IPv6, both computers can join an IPv4 VPN that puts them on one network (Radmin
VPN, Hamachi), or be on the same local network, and the invite carries the host's IPv4 address
on it:

```text
v6cast://26.1.2.3:47600#Abcd-2345-Efgh-6789-Jkmn
```

The host listens on IPv4 as well, on the same port. The invite holds the public IPv6 address by
default; the **Address** list on the invite card picks another of this computer's addresses
instead, each named by its network adapter (the VPN's adapter for Radmin or Hamachi). The choice
is kept for the next sessions while that address is there, and falls back to the public IPv6
address when it is gone. A host typed by hand takes `26.1.2.3` or `26.1.2.3:47600`. The firewall
rules above cover IPv4 too (Windows, firewalld). A VPN that hands out IPv6 addresses (Tailscale,
ZeroTier) works as well: its address shows in the list as a private IPv6 address.
