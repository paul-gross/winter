//! Read-only inspection of a scope and normalization of supervisor status facts.

use time::{Date, Duration, Month, OffsetDateTime, Time, Weekday};

use super::declarations::{self, PcService};
use super::instance::{self, CallEnvironment, Instance, PcScope, ProcessInfo, Supervisor};
use super::lifecycle::PcFailure;
use crate::pattern_match::fnmatchcase;
use crate::scope_env::LaunchEnvironment;
use crate::services::declarations::{Port, port_offset};
use crate::services::provider::{
    EnvStatus, Health, Invocation, ServiceStatus, State, StatusDocument, Target,
};

/// Observes only: no lock, directory creation, state write, or recovery.
pub(crate) fn status(
    call: &mut Invocation<'_, '_>,
    target: &Target,
    env: &LaunchEnvironment,
) -> Result<StatusDocument, PcFailure> {
    instance::presence(call.snapshot, call.root, call.host)?;
    let declarations =
        declarations::load(call.files, call.root, call.diagnostics).map_err(|error| {
            PcFailure::Declarations {
                root: call.root.to_path_buf(),
                error,
            }
        })?;
    let scope = PcScope::of(call.root, &target.scope);
    let socket = instance::socket_path(&scope, call)?;
    let mut supervisor = Supervisor {
        programs: call.programs,
        environment: CallEnvironment::Launch(env),
        diagnostics: call.diagnostics,
        root: call.root,
    };
    let processes = match instance::inspect(&socket, &mut supervisor, call.host)? {
        Instance::Absent { .. } => Vec::new(),
        Instance::Live { processes, .. } => processes,
        Instance::Stale { socket, cause } => {
            return Err(PcFailure::Unreachable {
                scope: scope.name,
                socket,
                cause,
            });
        }
        Instance::Malformed { socket, cause } => {
            return Err(PcFailure::Malformed {
                scope: scope.name,
                socket,
                cause,
            });
        }
    };
    let (declared, base_key) = if scope.is_workspace() {
        (
            &declarations.workspace_services,
            "WINTER_WORKSPACE_PORT_BASE",
        )
    } else {
        (&declarations.services, "WINTER_PORT_BASE")
    };
    let base = env
        .env
        .iter()
        .rev()
        .find(|(key, _)| key == base_key)
        .and_then(|(_, text)| text.trim().parse::<i64>().ok());
    let selected = |name: &str| {
        fnmatchcase(&scope.name, &target.scope)
            && fnmatchcase(name, target.service.as_deref().unwrap_or("*"))
    };
    let mut services = Vec::new();
    for declaration in declared {
        if selected(&declaration.name) {
            let process = processes
                .iter()
                .find(|process| process.name == declaration.name);
            services.push(service_status(
                &scope,
                &declaration.name,
                Some(declaration),
                process,
                base,
            ));
        }
    }
    for process in &processes {
        if selected(&process.name) && !declared.iter().any(|decl| decl.name == process.name) {
            services.push(service_status(
                &scope,
                &process.name,
                None,
                Some(process),
                base,
            ));
        }
    }
    Ok(StatusDocument {
        envs: vec![EnvStatus {
            ownership: Default::default(),
            env: scope.name.clone(),
            session: Some(scope.name),
            port_base: base,
            services,
        }],
    })
}

fn service_status(
    scope: &PcScope,
    name: &str,
    declaration: Option<&PcService>,
    process: Option<&ProcessInfo>,
    base: Option<i64>,
) -> ServiceStatus {
    let state = match process {
        Some(process) if process.status == "Running" => State::Running,
        Some(process) if !process.is_stopped() => State::Unknown,
        _ => State::Stopped,
    };
    let health = match process {
        Some(process) if process.has_ready_probe && state == State::Stopped => Health::Unhealthy,
        Some(process) if process.is_ready == "Ready" => Health::Healthy,
        Some(process) if process.has_ready_probe => Health::Unhealthy,
        _ => Health::Unknown,
    };
    let port = match declaration.and_then(|decl| decl.port.as_ref()) {
        Some(Port::Literal(port)) => Some(*port),
        Some(Port::Expression(expression)) => base
            .zip(port_offset(expression))
            .and_then(|(base, offset)| base.checked_add(offset)),
        None => None,
    };
    ServiceStatus {
        runtime_id: None,
        name: name.to_owned(),
        state,
        health,
        ports: port
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .into_iter()
            .collect(),
        handle: process
            .filter(|process| process.pid != 0)
            .map(|process| process.pid.to_string()),
        log_path: Some(scope.log_path(name).to_string_lossy().into_owned()),
        since: process
            .and_then(|process| process.start_time.as_deref())
            .and_then(parse_time)
            .map(normalized),
    }
}

fn normalized(time: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second(),
        time.microsecond()
    )
}

/// Python-style ISO dates and date-times, with naive times interpreted as UTC and fractions truncated
/// to microseconds. The year floor applies to the supplied date, before conversion to UTC.
pub(crate) fn parse_time(text: &str) -> Option<OffsetDateTime> {
    let extended = text.as_bytes().get(4) == Some(&b'-');
    let week = text.as_bytes().get(if extended { 5 } else { 4 }) == Some(&b'W');
    let date_len = if week {
        if extended {
            if text.as_bytes().get(8) == Some(&b'-') {
                10
            } else {
                8
            }
        } else if text.as_bytes().get(7).is_some_and(u8::is_ascii_digit) {
            8
        } else {
            7
        }
    } else if extended {
        10
    } else {
        8
    };
    let raw_date = text.get(..date_len)?;
    for (index, byte) in raw_date.bytes().enumerate() {
        let separator = extended && (index == 4 || index == if week { 8 } else { 7 });
        let week_marker = week && index == if extended { 5 } else { 4 };
        if if separator {
            byte != b'-'
        } else if week_marker {
            byte != b'W'
        } else {
            !byte.is_ascii_digit()
        } {
            return None;
        }
    }
    let date_text = raw_date.replace('-', "");
    let year: i32 = date_text.get(..4)?.parse().ok()?;
    if year < 2000 {
        return None;
    }
    let date = if week {
        let week = date_text.get(5..7)?.parse().ok()?;
        let day = match date_text.get(7..).unwrap_or("") {
            "" | "1" => Weekday::Monday,
            "2" => Weekday::Tuesday,
            "3" => Weekday::Wednesday,
            "4" => Weekday::Thursday,
            "5" => Weekday::Friday,
            "6" => Weekday::Saturday,
            "7" => Weekday::Sunday,
            _ => return None,
        };
        Date::from_iso_week_date(year, week, day).ok()?
    } else {
        let month = Month::try_from(date_text.get(4..6)?.parse::<u8>().ok()?).ok()?;
        Date::from_calendar_date(year, month, date_text.get(6..8)?.parse().ok()?).ok()?
    };
    let rest = text.get(date_len..)?;
    if rest.is_empty() {
        return Some(date.midnight().assume_utc());
    }
    // fromisoformat permits any single Unicode character as the date/time separator.
    let clock = rest.get(rest.chars().next()?.len_utf8()..)?;
    let (clock, offset) = if let Some(clock) = clock.strip_suffix('Z') {
        (clock, 0)
    } else if let Some(index) = clock.find(['+', '-']) {
        let (clock_part, zone) = clock.split_at(index);
        let (hour, minute, second, micro) = clock_parts(zone.get(1..)?)?;
        let whole = i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
        let micros = whole * 1_000_000 + i64::from(micro);
        if micros >= 86_400_000_000 {
            return None;
        }
        (
            clock_part,
            if zone.starts_with('-') {
                -micros
            } else {
                micros
            },
        )
    } else {
        (clock, 0)
    };
    let (hour, minute, second, micro) = clock_parts(clock)?;
    let time = Time::from_hms_micro(hour, minute, second, micro).ok()?;
    date.with_time(time)
        .assume_utc()
        .checked_sub(Duration::microseconds(offset))
}

/// Both basic and colon-separated clocks; fractions after any supplied precision denote seconds.
fn clock_parts(text: &str) -> Option<(u8, u8, u8, u32)> {
    let (whole, fraction) = match text.find(['.', ',']) {
        Some(index) => (&text[..index], Some(&text[index + 1..])),
        None => (text, None),
    };
    let parts: Vec<&str> = if whole.contains(':') {
        whole.split(':').collect()
    } else {
        if !whole.is_ascii() || whole.len() % 2 != 0 {
            return None;
        }
        (0..whole.len())
            .step_by(2)
            .map(|index| &whole[index..index + 2])
            .collect()
    };
    if parts.is_empty()
        || parts.len() > 3
        || parts
            .iter()
            .any(|part| part.len() != 2 || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let hour = parts[0].parse().ok()?;
    let minute = parts.get(1).map_or(Some(0), |part| part.parse().ok())?;
    let second = parts.get(2).map_or(Some(0), |part| part.parse().ok())?;
    let mut micro = 0;
    if let Some(fraction) = fraction {
        if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        for index in 0..6 {
            micro = micro * 10 + u32::from(fraction.as_bytes().get(index).map_or(0, |b| b - b'0'));
        }
    }
    Some((hour, minute, second, micro))
}

#[cfg(test)]
mod tests {
    use super::{normalized, parse_time};

    #[test]
    fn python_iso_forms_and_fractional_offsets() {
        for (input, expected) in [
            ("20260101", "2026-01-01T00:00:00.000000Z"),
            ("2026-W01-4", "2026-01-01T00:00:00.000000Z"),
            ("2026W014T010203,12", "2026-01-01T01:02:03.120000Z"),
            ("2026-01-01🧊00:00:00", "2026-01-01T00:00:00.000000Z"),
            (
                "2026-01-01T00:00:00+02:00:00.1234567",
                "2025-12-31T21:59:59.876544Z",
            ),
            (
                "2026-01-01T00:00:00+00:00:00.5",
                "2025-12-31T23:59:59.500000Z",
            ),
            ("2026-01-01T00:00:00+01:60", "2025-12-31T22:00:00.000000Z"),
        ] {
            assert_eq!(
                parse_time(input).map(normalized).as_deref(),
                Some(expected),
                "{input}"
            );
        }
    }

    #[test]
    fn malformed_dates_clocks_and_out_of_range_offsets_are_not_times() {
        for input in [
            "2026-010-1",
            "2026--0101",
            "2026-01-01T24:00",
            "2026-01-01T00:00+24:00",
            "2026-01-01T00:00+23:60",
            "2026-01-01T00:00+99",
            "2026-01-01TT00:00",
        ] {
            assert_eq!(parse_time(input), None, "{input}");
        }
    }
}
