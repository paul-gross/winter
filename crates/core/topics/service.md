---
id: service
title: Service commands
---

The `service` commands act on the services of a workspace, through the service providers its configuration activates. A
provider is active when `.winter/config/service-<backend>/config.toml` exists and this version has that provider built
in.

- Read `winter-workspace context service/status` to report the state of the services.
- Read `winter-workspace context service/up` to start services.
- Read `winter-workspace context service/down` to stop services.
- Read `winter-workspace context service/restart` to restart services.
- Read `winter-workspace context service/logs` to print or follow the logs of services.
