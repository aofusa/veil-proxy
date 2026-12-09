# Veil Documentation

[← README](../../README.md) · [日本語](ja/README.md)

## Getting started

| Topic | Guide |
|-------|-------|
| Install, configuration file, validation, reload & shutdown | [running.md](running.md) |
| Container image (try it, your own config and files) | [container.md](container.md) |
| Configuration reference | [configuration.md](configuration.md) |
| Migrating from nginx | [migration-nginx.md](migration-nginx.md) |
| Migrating from Envoy | [migration-envoy.md](migration-envoy.md) |

## Routing, protocols & traffic

| Topic | Guide |
|-------|-------|
| Routing, redirects & headers | [routing.md](routing.md) |
| Load balancing, health checks & resilience | [load-balancing.md](load-balancing.md) |
| HTTP/2, HTTP/3 & WebSocket | [protocols.md](protocols.md) |
| L4 stream proxy | [l4-proxy.md](l4-proxy.md) |
| Compression, cache & buffering | [compression-cache.md](compression-cache.md) |
| TLS, kTLS & certificate reload | [tls.md](tls.md) |
| ACME: automatic certificates | [acme.md](acme.md) |
| WASM extensions | [wasm.md](wasm.md) |
| VDS: dynamic routes from a control plane | [vds.md](vds.md) ([schema](vds-schema.json)) |

## Operations & security

| Topic | Guide |
|-------|-------|
| Security & sandboxing | [security.md](security.md) |
| Metrics, Grafana dashboard, tracing & logging | [observability.md](observability.md) |
| Admin & cache purge APIs | [admin-api.md](admin-api.md) |
| Kubernetes (Helm chart, sidecar, Istio / Linkerd) | [kubernetes.md](kubernetes.md) |
| Service mesh data plane (veil as Envoy / linkerd2-proxy) | [mesh.md](mesh.md) |

## API server library

| Topic | Guide |
|-------|-------|
| API server library (Rust, C, Python) | [library.md](library.md) |
| Rust helper crate `veil-proxy-kit` (cookies, CORS, JWT, sessions, DI, tasks) | [library-kit.md](library-kit.md) |
| API library in production (recommended settings) | [library-production.md](library-production.md) |

## Platforms, building, performance & development

| Topic | Guide |
|-------|-------|
| Platforms & runtime backends | [platforms.md](platforms.md) |
| Building & packaging | [building.md](building.md) |
| Performance tuning & benchmarks | [performance.md](performance.md) |
| Feature overview | [features.md](features.md) |
| Testing (developers) | [testing.md](testing.md) |
| References & logos | [references.md](references.md) |

Other documents:

- [examples/config.toml](../../examples/config.toml) — commented reference of every configuration key
- [docs/perf/README.md](../perf/README.md) — latest benchmark results
- [docs/history/](../history/) — design history and lessons learned (developers)
- [AGENTS.md](../../AGENTS.md) — contributor charter (design philosophy and hot-path rules)
- [docs/dev/](../dev/README.md) — contributor notes: constraints, workflow and testing
