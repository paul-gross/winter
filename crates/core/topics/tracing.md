---
id: tracing
title: What a command sends to a trace collector
---

Tracing is off unless `WINTER_OTEL_EXPORTER_OTLP_ENDPOINT` is set and not blank; the installed `winter` reads the same
variable. `OTEL_SDK_DISABLED=true` turns it off, and the generic `OTEL_EXPORTER_OTLP_*` variables are ignored.

When it is on, each invocation that names a command or a group, its `--help` and usage errors included, ends by sending
one span in one `POST` to the endpoint followed by `/v1/traces`. `--version`, the root help, and a command line that
names no command or group send nothing, and neither does a call whose `TRACEPARENT` says the caller did not sample it,
or one whose exporter cannot be set up, as on a machine whose certificate store is empty. The end of a command waits at
most 100 ms for the export. A failed export changes neither stdout nor the exit code, and is reported only as a log
record under `-v` or a `WINTER_LOG_LEVEL` of `ERROR` or below.

**What is sent:**

- The span name, `winter` and the command path, as in `winter env index`, which is also the attribute
  `winter.workspace.command`.
- `error.type` when the exit code is not 0: a name from a fixed list, such as `Usage`.
- For `env export`, `winter.workspace.env`: the part of the scope before the first `/`, unless it is empty or
  `workspace`. It can be a name no environment has, even when the command fails.
- The start and end instants and the span's ids. The start comes from a valid `WINTER_LAUNCH_TIME`; a sampled
  `TRACEPARENT` supplies the trace id and parent span id.
- The service name, from `OTEL_SERVICE_NAME`, else `service.name` in `OTEL_RESOURCE_ATTRIBUTES`, else
  `winter-workspace`, and every other entry of `OTEL_RESOURCE_ATTRIBUTES`.
- The headers in `WINTER_OTEL_EXPORTER_OTLP_HEADERS`, which may hold credentials, except `content-type` (always the
  protobuf one) and any header whose value is not legal in HTTP, which a log record names without its value.
- What the tracing library and HTTP client add, such as the instrumentation scope name and a `User-Agent`.

**What is never sent:** any argument or option value other than the `winter.workspace.env` prefix above, any path,
message, command output, lookup command line, or resolved value, and any environment variable not named here.

The collector's redirects are followed, so the request and its headers can reach an address the collector names. The
standard proxy variables, `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY`, in either case, are honoured, and a
user name and password in a proxy's address are sent to that proxy.

`dashboard` also sends spans while it runs. Each refresh or load is its own trace, linked to the command span. Ended
spans are flushed about every 5 s, one request per flush that has any; a failed flush is never reported. On quit the
last request carries the command span and anything unsent, within the same 100 ms, and is named by a log record if it
misses it.
