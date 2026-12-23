# PARITY.md — tollgate-module-basic-rust vs tollgate-module-basic-go

Living document. Reference: Go `main` @ `1377a87` (behavioral spec unless
documented as bug). Rust under test: branch `parity/m1-vm-parity`.
PRTA: Amperstrand fork @ `15eab12` + upstream merge (`f01a2a5`), branch
`parity/rust-basic-amperstrand`.

Environment (recorded 2026-09-26): Ubuntu 24.04.4, kernel 7.0.0-28-generic,
x86_64, 16 vCPU, KVM available (`/dev/kvm`, kvm_amd nested=1), rustc/cargo
1.98.1, QEMU 8.2.2, Python 3.12.3, Go 1.25.8 (pinned CI: 1.26.8 — local build
used TG_ALLOW_GO_MISMATCH=1).

Repo SHAs at start:
- tollgate-module-basic-rust: `6c68e210a8e465f22cc2203893e6fdfc6fe6fcb0`
- tollgate-module-basic-go: `1377a8766787365bc20a148794c8fe27647dbd5d`
- physical-router-test-automation (fork): `15eab1244706baa8ac71243b2e2aad3c6d12770f`
- physical-router-test-automation (upstream parent): `f01a2a572f2e3a2e5cec09f864a2ed3ea57a2d16`

OpenWrt VM: 24.10.1 r28597-0425664679 (x86_64, QEMU, KVM).

## Dependency audit (2026-09-26)

| Crate | Before | After | Note |
|---|---|---|---|
| cashu (direct) | 0.17.3 | 0.18.1 | dedupe — was 0.17 direct + 0.18 via cdk |
| cdk / cdk-sqlite | 0.18.0 | 0.18.1 | matches PRTA lab mint (0.18.0 line) |
| tokio | 1.53.1 | (semver-refreshed) | |
| axum | 0.8.9 | — | current |
| thiserror | 1.0.69 | 1.0.69 | v2 exists; deferred (no functional gain) |
| rand | 0.8.7 | 0.8.7 | 0.9 exists; secp256k1 0.29 pins 0.8 API |
| secp256k1 | 0.29.1 | 0.29.1 | current |

Binary size: 10,668,832 → 10,581,664 B (x86_64-gnu, −0.8%);
x86_64-musl static: 10,235,144 B. Go ipk: 8,353,734 B (8.0 MB, daemon+CLI+assets).

cdk-common 0.18.1 contains no `AtomicU64` — the mipsel 32-bit-atomics
`[patch.crates-io]` contingency remains inactive (comment in Cargo.toml).
Cross-lanes: x86_64-musl verified locally; aarch64/armv7 spot-check pending
(docker+cross available); mips/mipsel CI-only (nightly build-std).

## Feature matrix

Status legend: PASS / PARTIAL / FAIL / NOT TESTED / BLOCKED.

| # | Feature | Go ref location | Rust location | Go tests | Rust tests | PRTA | VM validated? | Status | Known semantic differences | Required work |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | PRTA rust-basic repo mapping | — | PRTA lib/backend.py:55 | — | — | yes | n/a | PASS | now Amperstrand (fork commit) | — |
| 2 | Daemon binary path | pkg /usr/bin/tollgate-wrt | build-ipk.sh installs /usr/bin/tollgate-wrt | — | — | — | pending | PASS (fixed) | init.d/tollgate-wrt + openwrt Makefile aligned (commit f820a15) | VM install test |
| 3 | Operator CLI client (`tollgate status/version/health/wallet/config…`) | /usr/bin/tollgate (cobra) | multi-call dispatch + JSON CLIMessage protocol (a3be466) | yes | partial | partial | VM (run2c: version/status/health + wallet balance/info via socket) | PARTIAL | CLI verified on VM | `wallet send` subcommand missing (G2) |
| 4 | gonuts-export migration helper shipped | n/a (Go native) | tools/gonuts-export | — | — | — | pending | PASS (fixed) | built+shipped in ipk (commit f820a15) | VM migration test |
| 5 | Packaging payload parity | 5 binaries, hotplug, 3×nft, man8 | ported all but man pages + /usr/bin/tollgate symlink | — | — | — | pending | PARTIAL | man8 pages P3-deferred; CLI symlink lands with #3 | VM install/upgrade test |
| 6 | GET /whoami semantics | main.go handler: 200 `mac=` always | whoami.rs: 200 `mac=` always | yes | yes | parity test | host | PASS (fixed fa0d7a2) | | |
| 7 | POST/GET /ln-invoice semantics | main.go handleLightningInvoicePost/Get | ln_invoice.rs | yes | yes | parity test | host | PASS (fixed fa0d7a2) | code/retry_after fields, device-unresolved, quote-MAC binding, amount+mint_url required, 1M sats ceiling | VM: real quote lifecycle |
| 8 | Payment: valid token | merchant.PurchaseSession | pay.rs | yes | yes | parity payment matrix | host | PASS | | |
| 9 | Payment: double-spend rejection | merchant | pay.rs | yes | yes | parity payment matrix | host | PASS | | |
| 10 | Payment: malformed/unknown-mint | main.go | pay.rs | yes | yes | parity payment matrix | host | PASS | | |
| 11 | Payment: below-minimum fund safety | merchant (validate before receive) | pay.rs | yes | yes | parity payment matrix + NUT-07 | host | PASS | Rust does NOT consume the below-min token (old defect fixed in main) | |
| 12 | Payment: concurrent receives | gonuts (races: duplicate outputs) | CDK atomic counters | yes | yes | parity payment matrix | host | PASS (Rust better) | Go 2/5 grants under concurrency (gonuts counter race); Rust 5/5 — documented deliberate improvement | Go-side known issue |
| 13 | Payment: trailing-slash mint config | canonicalization | wallet | yes | yes | parity payment matrix | host | PASS | | |
| 14 | Nostr discovery (kind 10021 tags) | main.go handler | routes/discovery.rs | yes | yes | parity test | host | PASS | | |
| 15 | First-boot default config.json on disk | config_manager.go:347 EnsureDefaultConfig (writes default when missing/empty/invalid, backs up unusable file) | config::ensure_default_config (3054f82) | yes | yes (4 unit tests) | config fixtures | VM (run2: file created after clean install) | PASS | empty/unparseable backed up under config_backups/, profit_share reset, ensure_defaults normalize | — |
| 16 | Listener address family | main.go ":2121" dual-stack | main.rs binds [::]:2121, 0.0.0.0 fallback (a7c2f06) | implicit | — | restart health probes | VM ([::1] + 127.0.0.1 both answer) | PASS | was 0.0.0.0-only → every [::1] probe failed | — |
| 17 | Client IP normalization for mapped v6 peers | Go net reports ::ffff:a.b.c.d as IPv4 | mac_resolver get_client_ip to_canonical() (b223437) | implicit | yes (2 unit tests) | payments via Debian VM | VM (price_per_step trio 3/3 — run1's failure class) | PASS | lease/ARP lookups + XFF loopback trust match Go | — |
| 18 | ipk container format | Go packaging (tar.gz ipk) | build-ipk.sh tar.gz (34714f4) | — | — | opkg 24.10 install | VM (clean install OK) | PASS | busybox-ar ipks rejected by opkg 24.10 | version pinning for upgrade-in-place |
| 19 | Identity endpoints (`/identity/reveal-seed` + friends, Go PR #193) | main.go PR #193 handlers | routes/identity.rs + identity.rs derive (5a65e3e) | yes | yes (golden vectors vs Go) | pr193 8/8 | VM (rust-verify-g123) | PASS | byte-identical derivation (NIP-06, npub, CGNAT IPv4, MACs, BIP39 passwords); +114,688 B musl | — |
| 20 | NUT-24 payment via X-Cashu header | not implemented in Go main | not implemented | — | — | nut18 gated | VM | N/A | neither backend implements /pay; test now skips like its siblings (prta 8c568a7) | product decision if NUT-24 is wanted |
| 21 | VM suite side-by-side (M1 gate) | go-baseline2 231/244/37 (clean harness) | rust consolidated 170/265/15 (run2..2d + verify) | — | — | local lab | VM | PASS (rust leads) | rust passes 11 where go fails (payment core); go passes 1 where rust fails; rust bad = 8 shared/env + 6 degraded-mode (go fails 5 of those too) | degraded-mode lifecycle = next milestone |
| 22 | GET /wan-health | wan_health_handler.go:25 handleWANHealth + src/wan_health @0ebff6ff | routes/wan_health.rs + wan_health.rs | yes | yes (handler + loader unit tests) | — | no (host unit tests only) | PASS (host unit tests) | field names match case-sensitively (Go: case-insensitively); a whole `tx_bitrate` prints `6.0` (Go: `6`); the 500 `error` text is the port's | VM: snapshot written by the collector |
| 23 | POST /session/ticket | main.go:1555 HandleSessionTicket + merchant/session_ticket.go:270 IssueSessionTicket @0ebff6ff | routes/session.rs + session/ticket.rs | yes | yes (route; the envelope byte for byte against one Go's own signer produced; the store) | — | no (host unit tests only) | PASS (host unit tests) | the signing key is drawn when the process starts (Go: at first use); a byte session that has just reached its cap still gets a ticket until the monitor retires the record, as in Go | VM: issue from a client with a live session |
| 24 | POST /session/rebind | main.go:1606 HandleSessionRebind + merchant/session_ticket.go:376 RebindSession @0ebff6ff | routes/session.rs + session/mod.rs (`rebind_move`) + valve.rs (`check_client_state`) | yes | yes (route; the move; the probe) | — | no (host unit tests only) | PASS (host unit tests) | the rollback is exact: it also puts back a record the move displaced at the new address, and leaves alone a session bought there meanwhile; a record standing at the new address keeps its grant ids (Go overwrites it and drops them); the move is saved before anything else is touched and marked unfinished until its metering baseline is saved and its gates seen to, and the monitor finishes any move left that way, keeping a baseline already on the record, as after a crash (Go keeps sessions in memory, so a crash ends them all); a session that has run out since its ticket was issued is refused, and one that runs out while the move is being made is not delivered, where Go checks only the handle (session_ticket.go:376-528); a move whose new address cannot be metered is put back rather than delivered, where Go warns and meters from zero when the baseline cannot be set; an address a session left is closed only while no live session stands there, since purchases take no ticket lock (Go closes it unconditionally); an attachment whose move is not finished has its gate opened by the move alone, never by a payment made for it meanwhile, and its record stays in the file past the end of its session until both gates are seen to; a rebind is deferred (503 `rebind-pending`) while a move is unfinished or a payment is in flight at either address, and a session bought where a move is unfinished takes over the closing of the old address (Go has no unfinished move: it opens and closes under no recovery, and keeps sessions in memory only); a payment that cannot open its gate puts back only the record it changed, and a gate it opened for an address the session was carried away from meanwhile is closed again (the payment paths hold no lock a rebind waits for); a ticket is verified as sent, spaces included (as Go) | VM: a MAC rotation on a live node |
| 25 | Upstream gateway probe | upstream_session_manager/tollgate_prober.go:46 ProbeGatewayWithContext + :153 performRequestWithContext @0ebff6ff | upstream_detector/gateway_prober.rs (`probe`, `probe_once`, `perform_request`) | yes (prober_content_type_test.go, prober_ip_validation_test.go) | yes (the request, against a scripted gateway; the address; the retries; the settings) | — | no (host unit tests only) | PARTIAL (an advertisement's signature is not verified) | exactly a 200 continues and nothing else is, and no redirect is followed, as Go (the probe continued on any 2xx); an answer past 1 MiB is refused where Go reads it cut and then fails to parse it — and, a refused request, it is retried, where Go's cut answer is a 200 and so is final; `probe_retry_count` of 0 makes no request, as Go; the address is checked before any request, as Go, and an IPv6 one is bracketed; `probe_timeout`, `probe_retry_count` and `probe_retry_delay` are used, as Go uses them (they were parsed and never read, and the probe was one 5 s attempt); a 200 that is no advertisement is not retried, as Go, which validates after the request; the wireless manager's pricing probe makes one attempt with `probe_timeout` and retries on its next tick, where Go probes once when a gateway connects and prices from the advertisement it keeps in the session; an advertisement is read for its kind and its tags only: its signature is not verified, where Go's `ValidateAdvertisement` refuses an unsigned one, and `require_valid_signature` is read by neither side; one pricing option is read, where Go lists them; a duration Go cannot read falls back to Go's default here, where Go refuses the configuration | verify an advertisement's signature before it is taken for a TollGate's; a probe on a node behind a TollGate |
