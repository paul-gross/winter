//! Resolving the bands of a scope into its variables: precedence, references, visibility, the rounds that settle
//! them, and what the output of a command entry claims, with the failures of doing so. No failure carries a
//! resolved value or a rendered command.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::config_model::{EnvBands, EnvCommand, EnvFormat, EnvValue, EnvVar, is_variable_name};
use crate::scope_env::lookup::{LookupError, LookupRequest};
use crate::scope_env::{Identity, MANAGED_NAMES, Scope, managed_variables};

/// The value a command entry's key holds when its command is not run.
pub const PLACEHOLDER: &str = "<unresolved:command>";

/// The managed variable no workspace-band entry ever sees.
const PORT_BASE: &str = "WINTER_PORT_BASE";

/// What running a command entry answers: the variables it yields, or why it failed.
type LookupAnswer = Result<Vec<(String, String)>, LookupError>;

/// Whether the command entries of a scope run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookups {
    Run,
    /// No command entry runs: the key of each holds [`PLACEHOLDER`].
    Mask,
}

/// The variables of a scope, each key once. Their order is not part of what a consumer may rely on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeEnv {
    pub vars: Vec<(String, String)>,
}

/// The variables of the scope of `identity`: its managed variables, overlaid with the entries of the bands the
/// scope selects from `bands`. Either every entry resolves or the answer is a failure.
///
/// Under [`Lookups::Run`] each command entry is handed to `run` once, when what it references is visible to it,
/// and the first failure of `run` is the answer. `run` answers the filtered output of the command: each name of
/// it is claimed unless a literal of higher precedence declares the name. An entry that read a lower literal
/// before an output replaced it keeps what it read.
///
/// Under [`Lookups::Mask`] `run` is never called.
pub fn resolve(
    bands: &EnvBands,
    identity: &Identity,
    lookups: Lookups,
    run: &mut dyn FnMut(&LookupRequest<'_>) -> LookupAnswer,
) -> Result<ScopeEnv, ResolutionError> {
    let effective = Effective::of(bands, &identity.scope);
    let mut state = State::seeded(&effective, managed_variables(identity));

    let mut pending: Vec<&Entry<'_>> = Vec::new();
    for entry in &effective.entries {
        match (entry.value, lookups) {
            (EnvValue::Command(_), Lookups::Mask) => state.mask(entry),
            _ => pending.push(entry),
        }
    }

    while !pending.is_empty() {
        let waiting = state.round(&pending, run)?;
        if waiting.len() == pending.len() {
            return Err(ResolutionError::Unresolved(state.unresolved(&waiting)));
        }
        pending = waiting;
    }
    Ok(state.into_scope_env())
}

/// Where an entry stands in precedence: its band's rank, then its index within that band.
type Position = (u8, usize);

/// The entry that holds a key once the bands are laid over one another.
struct Entry<'a> {
    key: &'a str,
    band: String,
    value: &'a EnvValue,
    position: Position,
}

impl Entry<'_> {
    /// Whether the entry is of the workspace band, which sees only that band and the managed variables.
    fn restricted(&self) -> bool {
        self.position.0 == 0
    }

    fn is_shell(&self) -> bool {
        matches!(self.value, EnvValue::Command(command) if command.shell)
    }

    /// Whether the entry is a command whose output names the keys it supplies.
    fn is_import(&self) -> bool {
        matches!(self.value, EnvValue::Command(command) if command.format != EnvFormat::Raw)
    }

    /// The names the entry's template references, sorted.
    fn references(&self) -> Result<BTreeSet<&str>, ResolutionError> {
        let parts = parts(self.template()).map_err(|token| token_error(self, token))?;
        Ok(parts
            .into_iter()
            .filter_map(|part| match part {
                Part::Reference { name, .. } => Some(name),
                Part::Text(_) => None,
            })
            .collect())
    }

    /// The string whose references the entry waits on.
    fn template(&self) -> &str {
        match self.value {
            EnvValue::Literal(text) => text,
            EnvValue::Command(EnvCommand { command, .. }) => command,
        }
    }
}

/// The effective entries of a scope, each key in the place of its first declaration.
struct Effective<'a> {
    entries: Vec<Entry<'a>>,
    places: HashMap<&'a str, usize>,
}

impl<'a> Effective<'a> {
    /// A later band's entry replaces an earlier one of the same key.
    fn of(bands: &'a EnvBands, scope: &Scope) -> Self {
        let mut selected: Vec<(String, &[EnvVar])> =
            vec![("env.workspace.vars".to_owned(), &bands.workspace)];
        if let Scope::Feature(name) = scope {
            selected.push(("env.feature.vars".to_owned(), &bands.feature));
            if let Some((_, vars)) = bands.named.iter().find(|(named, _)| named == name) {
                selected.push((format!("env.{name}.vars"), vars));
            }
        }

        let mut effective = Effective {
            entries: Vec::new(),
            places: HashMap::new(),
        };
        for (rank, (band, vars)) in (0..).zip(selected) {
            for (index, var) in vars.iter().enumerate() {
                let entry = Entry {
                    key: &var.key,
                    band: band.clone(),
                    value: &var.value,
                    position: (rank, index),
                };
                match effective.places.get(entry.key) {
                    Some(&place) => effective.entries[place] = entry,
                    None => {
                        effective.places.insert(entry.key, effective.entries.len());
                        effective.entries.push(entry);
                    }
                }
            }
        }
        effective
    }

    fn get(&self, key: &str) -> Option<&Entry<'a>> {
        self.places.get(key).map(|&place| &self.entries[place])
    }
}

/// A claimed value. `None` is the position of a managed variable, which ranks below every entry.
struct Claim {
    position: Option<Position>,
    value: String,
}

/// Replaces what `claims` holds for `key` when nothing does, or what does ranks lower, and answers whether it did.
fn outrank(
    claims: &mut HashMap<String, Claim>,
    key: &str,
    value: &str,
    position: Position,
) -> bool {
    let position = Some(position);
    let accepted = claims.get(key).is_none_or(|held| held.position < position);
    if accepted {
        let value = value.to_owned();
        claims.insert(key.to_owned(), Claim { position, value });
    }
    accepted
}

/// What the rounds accumulate.
struct State<'e, 'a> {
    effective: &'e Effective<'a>,
    /// The managed variables as the identity gives them, whatever an entry later claims.
    base: Vec<(String, String)>,
    resolved: HashMap<String, Claim>,
    /// What the workspace band claimed, kept apart so that a higher band never changes what that band sees.
    workspace_claims: HashMap<String, Claim>,
    /// The keys of masked command entries: a reference to one renders [`PLACEHOLDER`] and never waits.
    gated: HashSet<&'a str>,
    /// The keys whose value is now the output of a command.
    command_held: HashSet<String>,
    /// The keys no entry declares, in the order command output first claimed them.
    imported: Vec<String>,
}

impl<'e, 'a> State<'e, 'a> {
    /// A managed name that an entry declares is held back until that entry's claim lands, so that no other
    /// entry reads the value it is about to replace.
    fn seeded(effective: &'e Effective<'a>, base: Vec<(String, String)>) -> Self {
        let resolved = base
            .iter()
            .filter(|(name, _)| effective.get(name).is_none())
            .map(|(name, value)| {
                let claim = Claim {
                    position: None,
                    value: value.clone(),
                };
                (name.clone(), claim)
            })
            .collect();
        State {
            effective,
            base,
            resolved,
            workspace_claims: HashMap::new(),
            gated: HashSet::new(),
            command_held: HashSet::new(),
            imported: Vec::new(),
        }
    }

    fn base_value(&self, name: &str) -> Option<&str> {
        self.base
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, value)| value.as_str())
    }

    /// The value `entry` sees under `name`.
    fn visible(&self, entry: &Entry<'_>, name: &str) -> Option<&str> {
        let seen = if !entry.restricted() {
            self.resolved.get(name).map(|claim| claim.value.as_str())
        } else if MANAGED_NAMES.contains(&name) {
            self.base_value(name).filter(|_| name != PORT_BASE)
        } else if self.effective.get(name).is_some_and(Entry::restricted) {
            self.workspace_claims
                .get(name)
                .map(|claim| claim.value.as_str())
        } else {
            None
        };
        // An entry that declares a managed name reads the managed value under its own name.
        seen.or_else(|| {
            self.base_value(name)
                .filter(|_| name == entry.key && !(entry.restricted() && name == PORT_BASE))
        })
    }

    /// Everything `entry` sees, by name.
    fn view(&self, entry: &Entry<'_>) -> Vec<(String, String)> {
        let names: BTreeSet<&str> = MANAGED_NAMES
            .into_iter()
            .chain(self.resolved.keys().map(String::as_str))
            .chain(self.workspace_claims.keys().map(String::as_str))
            .collect();
        names
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), self.visible(entry, name)?.to_owned())))
            .collect()
    }

    /// Claims `key` for `entry`, and answers whether the scope took the value. A workspace-band entry's claim is
    /// ranked apart in what that band sees, so it may land there alone.
    fn claim(&mut self, entry: &Entry<'_>, key: &str, value: &str) -> bool {
        let accepted = outrank(&mut self.resolved, key, value, entry.position);
        if entry.restricted() {
            outrank(&mut self.workspace_claims, key, value, entry.position);
        }
        accepted
    }

    /// A key that starts with `_` is never exported, so it is neither claimed nor gated.
    fn mask(&mut self, entry: &Entry<'a>) {
        if !entry.key.starts_with('_') {
            self.claim(entry, entry.key, PLACEHOLDER);
            self.gated.insert(entry.key);
        }
    }

    /// The names `entry` references that it neither sees nor has gated, sorted.
    fn missing<'t>(&self, entry: &'t Entry<'_>) -> Result<BTreeSet<&'t str>, ResolutionError> {
        let mut names = entry.references()?;
        names.retain(|name| !self.gated.contains(name) && self.visible(entry, name).is_none());
        Ok(names)
    }

    /// Attempts each of `pending` once, and answers those still pending. The `shell = true` entries come last, in
    /// precedence order, and one that references anything waits while an import is still ahead of it, so that no
    /// output can reach a shell command line by arriving late. A shell import stops being ahead once it has had
    /// its turn, so that two of them never hold each other back.
    fn round<'p>(
        &mut self,
        pending: &[&'p Entry<'a>],
        run: &mut dyn FnMut(&LookupRequest<'_>) -> LookupAnswer,
    ) -> Result<Vec<&'p Entry<'a>>, ResolutionError> {
        let (mut shell, others): (Vec<_>, Vec<_>) =
            pending.iter().copied().partition(|entry| entry.is_shell());
        let mut waiting = Vec::new();
        for entry in others {
            if !self.attempt(entry, run)? {
                waiting.push(entry);
            }
        }

        let mut imports_ahead: HashSet<&str> = waiting
            .iter()
            .chain(&shell)
            .filter(|entry| entry.is_import())
            .map(|entry| entry.key)
            .collect();
        shell.sort_by_key(|entry| entry.position);
        for entry in shell {
            imports_ahead.remove(entry.key);
            // A template that does not parse is not held: attempting it ends the rounds with its token.
            let held = !imports_ahead.is_empty()
                && entry.references().is_ok_and(|names| !names.is_empty());
            if held || !self.attempt(entry, run)? {
                waiting.push(entry);
            }
        }
        Ok(waiting)
    }

    /// Renders or runs `entry` and claims what it yields, if it can; `false` leaves it pending.
    fn attempt(
        &mut self,
        entry: &Entry<'_>,
        run: &mut dyn FnMut(&LookupRequest<'_>) -> LookupAnswer,
    ) -> Result<bool, ResolutionError> {
        if !self.missing(entry)?.is_empty() {
            return Ok(false);
        }
        match entry.value {
            EnvValue::Literal(template) => {
                let value = self.rendered(entry, template)?;
                if self.claim(entry, entry.key, &value) {
                    self.command_held.remove(entry.key);
                }
            }
            EnvValue::Command(command) => self.look_up(entry, command, run)?,
        }
        Ok(true)
    }

    /// `template` as `entry` sees what it references.
    fn rendered(&self, entry: &Entry<'_>, template: &str) -> Result<String, ResolutionError> {
        render(template, |name| {
            if self.gated.contains(name) {
                Some(Substitute::Gated)
            } else {
                self.visible(entry, name).map(Substitute::Text)
            }
        })
        .map_err(|fault| render_error(entry, fault))
    }

    /// Runs the command of `entry` and claims the names of its output.
    fn look_up(
        &mut self,
        entry: &Entry<'_>,
        command: &EnvCommand,
        run: &mut dyn FnMut(&LookupRequest<'_>) -> LookupAnswer,
    ) -> Result<(), ResolutionError> {
        if command.shell
            && let Some(name) = entry
                .references()?
                .into_iter()
                .find(|&name| self.command_held.contains(name))
        {
            return Err(ResolutionError::ShellReference {
                band: entry.band.clone(),
                key: entry.key.to_owned(),
                name: name.to_owned(),
            });
        }
        // The lookup renders the command in its own way; this refuses an offset that cannot be applied first.
        self.rendered(entry, &command.command)?;
        let visible = self.view(entry);
        let output = run(&LookupRequest {
            band: &entry.band,
            key: entry.key,
            entry: command,
            visible: &visible,
        })?;
        for (name, value) in output {
            let declared = self.effective.get(&name);
            let outranked = declared.is_some_and(|held| {
                matches!(held.value, EnvValue::Literal(_)) && held.position > entry.position
            });
            let undeclared = declared.is_none();
            if outranked || !self.claim(entry, &name, &value) {
                continue;
            }
            // A name stays command-held until a literal claims it, so the first claim is the one that lists it.
            if self.command_held.insert(name.clone()) && undeclared {
                self.imported.push(name);
            }
        }
        Ok(())
    }

    /// One line for each pending entry and name it still misses, sorted by key and then by name.
    fn unresolved(&self, pending: &[&Entry<'_>]) -> Vec<Unresolved> {
        // A template that does not parse ended the rounds when it was attempted: no entry holds one back.
        let missing: HashMap<&str, BTreeSet<&str>> = pending
            .iter()
            .map(|&entry| (entry.key, self.missing(entry).unwrap_or_default()))
            .collect();
        let mut sorted = pending.to_vec();
        sorted.sort_by_key(|entry| entry.key);

        let mut lines = Vec::new();
        for entry in sorted {
            let line = |cause| Unresolved {
                band: entry.band.clone(),
                key: entry.key.to_owned(),
                cause,
            };
            let names = &missing[entry.key];
            if names.is_empty() {
                lines.push(line(UnresolvedCause::ShellWithheld));
            }
            lines.extend(
                names
                    .iter()
                    .map(|&name| line(self.cause(entry, name, &missing))),
            );
        }
        lines
    }

    /// Why `entry` never saw `name`; `missing` holds what each pending entry misses.
    fn cause(
        &self,
        entry: &Entry<'_>,
        name: &str,
        missing: &HashMap<&str, BTreeSet<&str>>,
    ) -> UnresolvedCause {
        let owned = name.to_owned();
        // Another band's key is reachable, so that the line says it is not visible rather than undefined.
        let reachable = !(entry.restricted() && name == PORT_BASE)
            && (self.base_value(name).is_some() || self.effective.get(name).is_some());
        if !reachable {
            return UnresolvedCause::Undefined { name: owned };
        }
        let pending = missing.contains_key(name);
        // A command entry explains a missing key only to an entry that could have seen what it claimed.
        let seen_command = self
            .effective
            .get(name)
            .filter(|target| !entry.restricted() || target.restricted())
            .and_then(|target| match target.value {
                EnvValue::Command(command) => Some(command),
                EnvValue::Literal(_) => None,
            });
        match seen_command {
            Some(command) if !pending => UnresolvedCause::Unclaimed {
                name: owned,
                why: unclaimed(name, command),
            },
            _ if in_cycle(name, missing) => UnresolvedCause::Cycle { name: owned },
            _ if pending => UnresolvedCause::Blocked { name: owned },
            _ => UnresolvedCause::NotVisible { name: owned },
        }
    }

    /// The managed variables in their order, then the declared keys in effective order, then the imported keys.
    fn into_scope_env(mut self) -> ScopeEnv {
        let keys = MANAGED_NAMES.into_iter().chain(
            self.effective
                .entries
                .iter()
                .map(|entry| entry.key)
                .filter(|key| !MANAGED_NAMES.contains(key)),
        );
        let vars = keys
            .chain(self.imported.iter().map(String::as_str))
            .filter_map(|key| self.resolved.remove_entry(key))
            .map(|(key, claim)| (key, claim.value))
            .collect();
        ScopeEnv { vars }
    }
}

/// Why the command entry that declares `name` did not claim it.
fn unclaimed(name: &str, command: &EnvCommand) -> Unclaimed {
    let exported = |exports: &Vec<String>| exports.iter().any(|export| export == name);
    if name.starts_with('_') {
        Unclaimed::Anonymous
    } else if command
        .exports
        .as_ref()
        .is_some_and(|exports| !exported(exports))
    {
        Unclaimed::NotExported
    } else if command.format != EnvFormat::Raw {
        Unclaimed::MultiValueLabel(command.format)
    } else {
        Unclaimed::NotInOutput
    }
}

/// Whether `start` reaches itself through the names pending entries miss.
fn in_cycle(start: &str, missing: &HashMap<&str, BTreeSet<&str>>) -> bool {
    let mut seen = HashSet::new();
    let mut next: Vec<&str> = missing.get(start).into_iter().flatten().copied().collect();
    while let Some(name) = next.pop() {
        if name == start {
            return true;
        }
        if seen.insert(name) {
            next.extend(missing.get(name).into_iter().flatten().copied());
        }
    }
    false
}

/// A stretch of a template.
enum Part<'t> {
    Text(&'t str),
    /// `${name}`, or `${name+offset}`.
    Reference {
        name: &'t str,
        offset: Option<&'t str>,
    },
}

/// The parts of `template`, or the first `${…}` that is no reference. A `${` that nothing closes is text.
fn parts(template: &str) -> Result<Vec<Part<'_>>, &str> {
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        let (text, token) = rest.split_at(start);
        let Some(end) = token.find('}') else {
            break;
        };
        let (token, after) = token.split_at(end + 1);
        let body = &token[2..end];
        let (name, offset) = match body.split_once('+') {
            Some((name, offset)) => (name, Some(offset)),
            None => (body, None),
        };
        let is_offset = offset.is_none_or(|digits| {
            !digits.is_empty() && digits.chars().all(|next| next.is_ascii_digit())
        });
        if !is_variable_name(name) || !is_offset {
            return Err(token);
        }
        parts.push(Part::Text(text));
        parts.push(Part::Reference { name, offset });
        rest = after;
    }
    parts.push(Part::Text(rest));
    Ok(parts)
}

/// What a reference is replaced from.
pub(crate) enum Substitute<'v> {
    Text(&'v str),
    /// A masked command's key: [`PLACEHOLDER`], whatever the offset.
    Gated,
}

/// Why a template does not render.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RenderFault {
    /// A `${…}` that is no reference, as the template has it.
    Token(String),
    /// A reference `value_of` has no value for.
    Missing(String),
    /// A `${name+offset}` whose value is no integer, or whose sum does not fit.
    Offset { name: String, offset: String },
}

/// `template` with each reference replaced by what `value_of` gives for its name. A value is inserted as it
/// is: nothing reads the result again.
pub(crate) fn render<'v>(
    template: &str,
    value_of: impl Fn(&str) -> Option<Substitute<'v>>,
) -> Result<String, RenderFault> {
    let mut rendered = String::new();
    for part in parts(template).map_err(|token| RenderFault::Token(token.to_owned()))? {
        match part {
            Part::Text(text) => rendered.push_str(text),
            Part::Reference { name, offset } => match (value_of(name), offset) {
                (None, _) => return Err(RenderFault::Missing(name.to_owned())),
                (Some(Substitute::Gated), _) => rendered.push_str(PLACEHOLDER),
                (Some(Substitute::Text(value)), None) => rendered.push_str(value),
                (Some(Substitute::Text(value)), Some(offset)) => {
                    let sum = add_offset(value, offset).ok_or_else(|| RenderFault::Offset {
                        name: name.to_owned(),
                        offset: offset.to_owned(),
                    })?;
                    rendered.push_str(&sum.to_string());
                }
            },
        }
    }
    Ok(rendered)
}

/// `value` plus `offset`, when `value` is a decimal integer and it and the sum fit in 64 bits.
fn add_offset(value: &str, offset: &str) -> Option<i64> {
    // The parser of `i64` accepts an optional sign and ASCII digits, and nothing else.
    let value: i64 = value.parse().ok()?;
    let offset: i128 = offset.parse().ok()?;
    i64::try_from(offset.checked_add(i128::from(value))?).ok()
}

fn token_error(entry: &Entry<'_>, token: &str) -> ResolutionError {
    ResolutionError::Token {
        band: entry.band.clone(),
        key: entry.key.to_owned(),
        token: token.to_owned(),
    }
}

fn render_error(entry: &Entry<'_>, fault: RenderFault) -> ResolutionError {
    let band = entry.band.clone();
    let key = entry.key.to_owned();
    match fault {
        RenderFault::Token(token) => token_error(entry, &token),
        RenderFault::Missing(name) => ResolutionError::Unresolved(vec![Unresolved {
            band,
            key,
            cause: UnresolvedCause::Undefined { name },
        }]),
        RenderFault::Offset { name, offset } => ResolutionError::Offset {
            band,
            key,
            name,
            offset,
        },
    }
}

/// Why the bands of a scope do not resolve.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolutionError {
    /// A `${…}` that is no reference. `token` is the token as the entry declares it.
    #[error(
        "{band} key '{key}': unsupported substitution token '{token}'. Use ${{NAME}} or ${{NAME+N}} referencing a managed base var or another band entry."
    )]
    Token {
        band: String,
        key: String,
        token: String,
    },
    /// A `${NAME+N}` whose value is no integer, or whose sum does not fit.
    #[error(
        "{band} key '{key}': cannot apply +{offset} to '{name}': its value is not an integer, or the sum does not fit in 64 bits"
    )]
    Offset {
        band: String,
        key: String,
        name: String,
        offset: String,
    },
    /// A `shell = true` entry that references a key command output holds.
    #[error(
        "{band} key '{key}': a shell = true entry may not reference '{name}', a command-derived key — interpolating one command's output into another's shell command string is not supported."
    )]
    ShellReference {
        band: String,
        key: String,
        name: String,
    },
    /// Every entry still pending when a round accepts nothing, sorted by key and then by referenced name.
    #[error(
        "unable to resolve env-band entries after iteration made no further progress:{}",
        each_on_its_line(.0)
    )]
    Unresolved(Vec<Unresolved>),
    #[error(transparent)]
    Lookup(#[from] LookupError),
}

/// One line of an unresolved halt: an entry and why it stayed pending.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{band} key '{key}': {cause}")]
pub struct Unresolved {
    pub band: String,
    pub key: String,
    pub cause: UnresolvedCause,
}

/// Why a pending entry was never resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnresolvedCause {
    /// Nothing visible to the entry can ever supply the name.
    #[error(
        "reference to undefined variable '{name}' — reference a managed base var or another band entry."
    )]
    Undefined { name: String },
    /// The command entry that declares the name ran and did not claim it.
    #[error("reference to '{name}' can never be supplied — '{name}' {why}.")]
    Unclaimed { name: String, why: Unclaimed },
    /// The name reaches itself through pending references.
    #[error(
        "reference to '{name}' is part of a resolution cycle — '{name}' is itself never resolved."
    )]
    Cycle { name: String },
    /// The name is pending for a reason its own line gives.
    #[error(
        "reference to '{name}' is blocked — '{name}' is itself unresolved for a reason reported on its own line."
    )]
    Blocked { name: String },
    /// The name is resolved, but is no workspace-band key, and a workspace-band entry reads it.
    #[error(
        "reference to '{name}' is resolved but not visible here — '{name}' is resolved elsewhere, but is not itself a workspace-band key, and this entry only sees other workspace-band keys."
    )]
    NotVisible { name: String },
    /// A shell entry that was held back for the whole run.
    #[error(
        "a shell = true entry withheld for the whole run — its own references are satisfied, but a format = \"dotenv\"/\"json\" command entry elsewhere in the band set never resolved, so the shell refusal could never be decided."
    )]
    ShellWithheld,
}

/// Why a command entry that ran did not claim its declared key. It renders as what follows the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unclaimed {
    /// The key starts with `_`.
    #[error("is `_`-prefixed, an anonymous import slot that is never exported itself")]
    Anonymous,
    /// The key is outside the entry's `exports`.
    #[error("is excluded by the command entry's `exports` allow-list")]
    NotExported,
    /// The entry's format imports the keys of its output, and its declared key is only a label.
    #[error(
        "is a `format = \"{}\"` command entry's declared key, used only as a diagnostic label — its own key is never written; reference one of the keys its output emits instead",
        format_name(*.0)
    )]
    MultiValueLabel(EnvFormat),
    #[error("was not present in the command's own output")]
    NotInOutput,
}

/// The format as the configuration spells it.
fn format_name(format: EnvFormat) -> &'static str {
    match format {
        EnvFormat::Raw => "raw",
        EnvFormat::Dotenv => "dotenv",
        EnvFormat::Json => "json",
    }
}

/// Each unresolved entry on a line of its own, each line led by its newline.
fn each_on_its_line(unresolved: &[Unresolved]) -> String {
    unresolved
        .iter()
        .map(|entry| format!("\n{entry}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::scope_env::lookup::LookupFailure;

    fn unresolved(cause: UnresolvedCause) -> Unresolved {
        Unresolved {
            band: "env.feature.vars".to_owned(),
            key: "API_URL".to_owned(),
            cause,
        }
    }

    #[test]
    fn a_token_error_names_the_entry_and_renders_the_token_as_declared() {
        let error = ResolutionError::Token {
            band: "env.feature.vars".to_owned(),
            key: "API_URL".to_owned(),
            token: "${a b\\c}".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "env.feature.vars key 'API_URL': unsupported substitution token '${a b\\c}'. Use ${NAME} or \
             ${NAME+N} referencing a managed base var or another band entry."
        );
    }

    #[test]
    fn an_offset_error_names_the_entry_the_reference_and_the_offset() {
        let error = ResolutionError::Offset {
            band: "env.workspace.vars".to_owned(),
            key: "API_PORT".to_owned(),
            name: "BASE".to_owned(),
            offset: "7".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "env.workspace.vars key 'API_PORT': cannot apply +7 to 'BASE': its value is not an integer, or the \
             sum does not fit in 64 bits"
        );
    }

    #[test]
    fn a_shell_reference_error_names_the_entry_and_the_command_derived_key() {
        let error = ResolutionError::ShellReference {
            band: "env.alpha.vars".to_owned(),
            key: "LOGIN".to_owned(),
            name: "TOKEN".to_owned(),
        };

        assert!(
            error.to_string().starts_with(
                "env.alpha.vars key 'LOGIN': a shell = true entry may not reference 'TOKEN'"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_unresolved_error_has_one_line_for_each_entry() {
        let error = ResolutionError::Unresolved(vec![
            unresolved(UnresolvedCause::Undefined {
                name: "HOST".to_owned(),
            }),
            unresolved(UnresolvedCause::ShellWithheld),
        ]);

        let text = error.to_string();
        let lines: Vec<&str> = text.lines().collect();

        assert_eq!(lines.len(), 3, "{text}");
        for line in &lines[1..] {
            assert!(
                line.starts_with("env.feature.vars key 'API_URL': "),
                "{text}"
            );
        }
    }

    #[test]
    fn each_cause_names_the_entry_and_what_kept_it_pending() {
        let name = || "HOST".to_owned();
        let cases = [
            (
                UnresolvedCause::Undefined { name: name() },
                "reference to undefined variable 'HOST'",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::Anonymous,
                },
                "'HOST' is `_`-prefixed",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::NotExported,
                },
                "'HOST' is excluded by the command entry's `exports` allow-list",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::MultiValueLabel(EnvFormat::Dotenv),
                },
                "'HOST' is a `format = \"dotenv\"` command entry's declared key",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::MultiValueLabel(EnvFormat::Json),
                },
                "'HOST' is a `format = \"json\"` command entry's declared key",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::NotInOutput,
                },
                "'HOST' was not present in the command's own output",
            ),
            (
                UnresolvedCause::Cycle { name: name() },
                "'HOST' is part of a resolution cycle",
            ),
            (
                UnresolvedCause::Blocked { name: name() },
                "reference to 'HOST' is blocked",
            ),
            (
                UnresolvedCause::NotVisible { name: name() },
                "reference to 'HOST' is resolved but not visible here",
            ),
            (
                UnresolvedCause::ShellWithheld,
                "a shell = true entry withheld for the whole run",
            ),
        ];

        for (cause, expected) in cases {
            let text = unresolved(cause).to_string();

            assert!(
                text.starts_with("env.feature.vars key 'API_URL': "),
                "{text}"
            );
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn a_lookup_error_reads_as_its_own_text() {
        let lookup = LookupError {
            band: "env.feature.vars".to_owned(),
            key: "TOKEN".to_owned(),
            command: "vault read".into(),
            cwd: Path::new("/ws").into(),
            failure: LookupFailure::Timeout,
        };

        assert_eq!(
            ResolutionError::from(lookup).to_string(),
            "env.feature.vars key 'TOKEN': command `vault read` timed out after 30s"
        );
    }

    fn literal(key: &str, value: &str) -> EnvVar {
        EnvVar {
            key: key.to_owned(),
            value: EnvValue::Literal(value.to_owned()),
        }
    }

    fn command(key: &str, format: EnvFormat) -> EnvVar {
        EnvVar {
            key: key.to_owned(),
            value: EnvValue::Command(EnvCommand {
                command: "print-value".to_owned(),
                format,
                shell: false,
                exports: None,
            }),
        }
    }

    fn bands(workspace: Vec<EnvVar>, feature: Vec<EnvVar>) -> EnvBands {
        EnvBands {
            workspace,
            feature,
            named: Vec::new(),
        }
    }

    fn workspace_identity() -> Identity {
        Identity {
            scope: Scope::Workspace,
            index: 0,
            port_base: None,
            workspace_port_base: 4000,
            service_prefix: "acme".to_owned(),
            index_fault: None,
        }
    }

    fn alpha_identity() -> Identity {
        Identity {
            scope: Scope::Feature("alpha".to_owned()),
            index: 1,
            port_base: Some(4020),
            ..workspace_identity()
        }
    }

    /// Resolves under `lookups` with a callback that fails the test if it is called.
    fn resolved(
        bands: &EnvBands,
        identity: &Identity,
        lookups: Lookups,
    ) -> Result<ScopeEnv, ResolutionError> {
        resolve(bands, identity, lookups, &mut |request| {
            panic!("a command ran for {}", request.key)
        })
    }

    fn masked(bands: &EnvBands, identity: &Identity) -> ScopeEnv {
        resolved(bands, identity, Lookups::Mask).expect("a scope")
    }

    fn failure(bands: &EnvBands, identity: &Identity) -> ResolutionError {
        resolved(bands, identity, Lookups::Mask).expect_err("a failure")
    }

    fn value<'e>(env: &'e ScopeEnv, key: &str) -> Option<&'e str> {
        env.vars
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// The keys after the managed variables, with their values.
    fn band_vars(env: &ScopeEnv) -> Vec<(&str, &str)> {
        env.vars
            .iter()
            .filter(|(name, _)| !MANAGED_NAMES.contains(&name.as_str()))
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect()
    }

    fn line(band: &str, key: &str, cause: UnresolvedCause) -> Unresolved {
        Unresolved {
            band: band.to_owned(),
            key: key.to_owned(),
            cause,
        }
    }

    fn every_band() -> EnvBands {
        EnvBands {
            workspace: vec![literal("A", "workspace"), literal("B", "workspace")],
            feature: vec![literal("C", "feature")],
            named: vec![
                ("beta".to_owned(), vec![literal("BETA", "beta")]),
                (
                    "alpha".to_owned(),
                    vec![literal("D", "alpha"), literal("A", "alpha")],
                ),
            ],
        }
    }

    #[test]
    fn the_workspace_scope_reads_the_workspace_band_alone() {
        let env = masked(&every_band(), &workspace_identity());

        assert_eq!(band_vars(&env), [("A", "workspace"), ("B", "workspace")]);
        assert_eq!(env.vars[..4], managed_variables(&workspace_identity())[..]);
    }

    #[test]
    fn a_feature_reads_its_bands_and_a_later_entry_keeps_the_first_declarations_place() {
        let env = masked(&every_band(), &alpha_identity());

        assert_eq!(
            band_vars(&env),
            [
                ("A", "alpha"),
                ("B", "workspace"),
                ("C", "feature"),
                ("D", "alpha"),
            ]
        );
        assert_eq!(env.vars[..5], managed_variables(&alpha_identity())[..]);
    }

    #[test]
    fn a_replaced_entry_is_never_rendered() {
        let bands = bands(vec![literal("A", "${a-b}")], vec![literal("A", "kept")]);

        assert_eq!(value(&masked(&bands, &alpha_identity()), "A"), Some("kept"));
    }

    #[test]
    fn a_reference_to_a_key_declared_later_resolves() {
        let bands = bands(
            Vec::new(),
            vec![
                literal("URL", "http://${HOST}:${PORT}"),
                literal("HOST", "db"),
                literal("PORT", "${WINTER_PORT_BASE+3}"),
            ],
        );

        let env = masked(&bands, &alpha_identity());

        assert_eq!(value(&env, "URL"), Some("http://db:4023"));
    }

    #[test]
    fn an_offset_adds_to_a_decimal_integer() {
        let cases = [
            ("4020", "1", "4021"),
            ("-1", "1", "0"),
            ("+5", "007", "12"),
            ("-1", "9223372036854775808", "9223372036854775807"),
        ];

        for (port, offset, sum) in cases {
            let bands = bands(
                vec![
                    literal("PORT", port),
                    literal("NEXT", &format!("${{PORT+{offset}}}")),
                ],
                Vec::new(),
            );

            let env = masked(&bands, &workspace_identity());

            assert_eq!(value(&env, "NEXT"), Some(sum), "{port}+{offset}");
        }
    }

    #[test]
    fn an_offset_that_cannot_be_applied_names_the_reference_and_carries_no_value() {
        let cases = [
            ("1_0", "1"),
            (" 1", "1"),
            ("", "1"),
            ("9223372036854775808", "1"),
            ("9223372036854775807", "1"),
            ("1", "999999999999999999999999999999999999999999"),
        ];

        for (port, offset) in cases {
            let bands = bands(
                vec![
                    literal("PORT", port),
                    literal("NEXT", &format!("${{PORT+{offset}}}")),
                ],
                Vec::new(),
            );

            assert_eq!(
                failure(&bands, &workspace_identity()),
                ResolutionError::Offset {
                    band: "env.workspace.vars".to_owned(),
                    key: "NEXT".to_owned(),
                    name: "PORT".to_owned(),
                    offset: offset.to_owned(),
                },
                "{port:?}+{offset}"
            );
        }
    }

    #[test]
    fn any_other_substitution_is_a_token_as_declared() {
        let cases = [
            ("x${a-b}y", "${a-b}"),
            ("${}", "${}"),
            ("${1A}", "${1A}"),
            ("${A+}", "${A+}"),
            ("${A+-1}", "${A+-1}"),
            ("${A + 1}", "${A + 1}"),
            ("${${A}}", "${${A}"),
            ("${MISSING} ${a b}", "${a b}"),
        ];

        for (template, token) in cases {
            let bands = bands(vec![literal("KEY", template)], Vec::new());

            assert_eq!(
                failure(&bands, &workspace_identity()),
                ResolutionError::Token {
                    band: "env.workspace.vars".to_owned(),
                    key: "KEY".to_owned(),
                    token: token.to_owned(),
                },
                "{template}"
            );
        }
    }

    #[test]
    fn text_that_is_no_substitution_and_a_substituted_value_are_inserted_as_written() {
        // `OPEN` holds a `${` that nothing closes, and `HELD` a whole reference once rendered.
        let bands = bands(
            vec![
                literal("OPEN", "$HOME $ {x} ${X"),
                literal("DOLLAR", "$"),
                literal("HELD", "${DOLLAR}{X}"),
                literal("COPY", "$${HELD}"),
            ],
            Vec::new(),
        );

        let env = masked(&bands, &workspace_identity());

        assert_eq!(value(&env, "OPEN"), Some("$HOME $ {x} ${X"));
        assert_eq!(value(&env, "HELD"), Some("${X}"));
        assert_eq!(value(&env, "COPY"), Some("$${X}"));
    }

    #[test]
    fn a_workspace_entry_reading_another_bands_key_is_not_visible() {
        // `B` is the feature's own, and `C` is a workspace key the feature replaces.
        let bands = bands(
            vec![literal("A", "${B}${C}"), literal("C", "workspace")],
            vec![literal("B", "feature"), literal("C", "feature")],
        );
        let at = |name: &str| {
            let cause = UnresolvedCause::NotVisible {
                name: name.to_owned(),
            };
            line("env.workspace.vars", "A", cause)
        };

        assert_eq!(
            failure(&bands, &alpha_identity()),
            ResolutionError::Unresolved(vec![at("B"), at("C")])
        );
    }

    #[test]
    fn a_workspace_entry_is_not_told_why_another_bands_command_left_a_key_unclaimed() {
        let bands = bands(
            vec![literal("A", "${_IMPORT}")],
            vec![command("_IMPORT", EnvFormat::Dotenv)],
        );
        let cause = UnresolvedCause::NotVisible {
            name: "_IMPORT".to_owned(),
        };

        assert_eq!(
            failure(&bands, &alpha_identity()),
            ResolutionError::Unresolved(vec![line("env.workspace.vars", "A", cause)])
        );
    }

    #[test]
    fn a_workspace_entry_never_sees_the_port_base() {
        for key in ["A", PORT_BASE] {
            let bands = bands(vec![literal(key, "${WINTER_PORT_BASE}")], Vec::new());
            let cause = UnresolvedCause::Undefined {
                name: PORT_BASE.to_owned(),
            };

            // An entry that declares the name waits on itself, and still never sees it.
            assert_eq!(
                failure(&bands, &alpha_identity()),
                ResolutionError::Unresolved(vec![line("env.workspace.vars", key, cause)]),
                "{key}"
            );
        }
    }

    #[test]
    fn a_workspace_entry_keeps_seeing_its_own_bands_value_of_a_replaced_name() {
        let bands = bands(
            vec![literal("SEEN", "${WINTER_ENV_INDEX}")],
            vec![
                literal("WINTER_ENV_INDEX", "9"),
                literal("FEATURE_SEES", "${WINTER_ENV_INDEX}"),
            ],
        );

        let env = masked(&bands, &alpha_identity());

        assert_eq!(value(&env, "SEEN"), Some("1"));
        assert_eq!(value(&env, "FEATURE_SEES"), Some("9"));
    }

    #[test]
    fn an_entry_that_declares_a_managed_name_reads_the_managed_value() {
        let bands = bands(
            vec![literal(
                "WINTER_SERVICE_PREFIX",
                "${WINTER_SERVICE_PREFIX}-x",
            )],
            vec![literal("READ", "${WINTER_SERVICE_PREFIX}")],
        );

        let env = masked(&bands, &alpha_identity());

        assert_eq!(value(&env, "WINTER_SERVICE_PREFIX"), Some("acme-x"));
        assert_eq!(value(&env, "READ"), Some("acme-x"));
    }

    #[test]
    fn a_managed_name_that_an_entry_declares_is_not_read_before_its_claim() {
        let bands = bands(
            Vec::new(),
            vec![
                literal("READ", "${WINTER_SERVICE_PREFIX}"),
                literal("WINTER_SERVICE_PREFIX", "other"),
            ],
        );

        let env = masked(&bands, &alpha_identity());

        assert_eq!(value(&env, "READ"), Some("other"));
    }

    #[test]
    fn a_workspace_entry_reads_the_managed_value_of_a_name_its_own_band_redeclares() {
        let bands = bands(
            vec![
                literal("WINTER_SERVICE_PREFIX", "x"),
                literal("SEEN", "${WINTER_SERVICE_PREFIX}"),
            ],
            Vec::new(),
        );

        let env = masked(&bands, &alpha_identity());

        assert_eq!(value(&env, "SEEN"), Some("acme"));
        assert_eq!(value(&env, "WINTER_SERVICE_PREFIX"), Some("x"));
    }

    #[test]
    fn a_plain_value_replaces_a_managed_variable_in_place() {
        let bands = bands(
            vec![literal("A", "1")],
            vec![literal("WINTER_ENV_INDEX", "7")],
        );

        let env = masked(&bands, &alpha_identity());

        assert_eq!(env.vars[1], ("WINTER_ENV_INDEX".to_owned(), "7".to_owned()));
        assert_eq!(env.vars.len(), 6);
    }

    #[test]
    fn a_halt_names_each_entry_and_missing_name_sorted() {
        let bands = bands(
            vec![
                literal("Z_UNDEFINED", "${NOPE} ${ALSO} ${NOPE}"),
                literal("LOOP_B", "${LOOP_A}"),
                literal("LOOP_A", "${LOOP_B}"),
                literal("BEHIND", "${LOOP_A}"),
                literal("FINE", "1"),
            ],
            Vec::new(),
        );
        let name = |name: &str| name.to_owned();
        let at = |key, cause| line("env.workspace.vars", key, cause);

        assert_eq!(
            failure(&bands, &workspace_identity()),
            ResolutionError::Unresolved(vec![
                at(
                    "BEHIND",
                    UnresolvedCause::Cycle {
                        name: name("LOOP_A")
                    }
                ),
                at(
                    "LOOP_A",
                    UnresolvedCause::Cycle {
                        name: name("LOOP_B")
                    }
                ),
                at(
                    "LOOP_B",
                    UnresolvedCause::Cycle {
                        name: name("LOOP_A")
                    }
                ),
                at(
                    "Z_UNDEFINED",
                    UnresolvedCause::Undefined { name: name("ALSO") }
                ),
                at(
                    "Z_UNDEFINED",
                    UnresolvedCause::Undefined { name: name("NOPE") }
                ),
            ])
        );
    }

    #[test]
    fn an_entry_waiting_on_a_stuck_entry_is_blocked() {
        let bands = bands(
            vec![literal("FIRST", "${SECOND}"), literal("SECOND", "${NOPE}")],
            Vec::new(),
        );

        assert_eq!(
            failure(&bands, &workspace_identity()),
            ResolutionError::Unresolved(vec![
                line(
                    "env.workspace.vars",
                    "FIRST",
                    UnresolvedCause::Blocked {
                        name: "SECOND".to_owned()
                    }
                ),
                line(
                    "env.workspace.vars",
                    "SECOND",
                    UnresolvedCause::Undefined {
                        name: "NOPE".to_owned()
                    }
                ),
            ])
        );
    }

    #[test]
    fn a_masked_command_key_holds_the_placeholder_whatever_the_offset() {
        let bands = bands(
            vec![literal("COPY", "${KEY}"), literal("NEXT", "${KEY+1}")],
            vec![command("KEY", EnvFormat::Raw)],
        );

        let env = masked(&bands, &alpha_identity());

        for key in ["KEY", "COPY", "NEXT"] {
            assert_eq!(value(&env, key), Some(PLACEHOLDER), "{key}");
        }
    }

    #[test]
    fn a_masked_anonymous_key_is_never_exported_and_never_supplied() {
        let alone = bands(vec![command("_IMPORT", EnvFormat::Dotenv)], Vec::new());
        assert_eq!(band_vars(&masked(&alone, &workspace_identity())), []);

        let read = bands(
            vec![
                command("_IMPORT", EnvFormat::Dotenv),
                literal("A", "${_IMPORT}"),
            ],
            Vec::new(),
        );

        assert_eq!(
            failure(&read, &workspace_identity()),
            ResolutionError::Unresolved(vec![line(
                "env.workspace.vars",
                "A",
                UnresolvedCause::Unclaimed {
                    name: "_IMPORT".to_owned(),
                    why: Unclaimed::Anonymous
                }
            )])
        );
    }

    #[test]
    fn a_name_only_a_masked_import_would_supply_is_undefined() {
        let bands = bands(
            vec![
                command("IMPORT", EnvFormat::Dotenv),
                literal("URL", "${DB_PASSWORD}"),
            ],
            Vec::new(),
        );

        assert_eq!(
            failure(&bands, &workspace_identity()),
            ResolutionError::Unresolved(vec![line(
                "env.workspace.vars",
                "URL",
                UnresolvedCause::Undefined {
                    name: "DB_PASSWORD".to_owned()
                }
            )])
        );
    }

    #[test]
    fn a_command_entry_that_ran_without_claiming_its_key_says_why() {
        let entry = |format, exports: Option<&[&str]>| EnvCommand {
            command: "print-value".to_owned(),
            format,
            shell: false,
            exports: exports.map(|names| names.iter().map(|&name| name.to_owned()).collect()),
        };
        let cases = [
            (
                "_A",
                entry(EnvFormat::Json, Some(&[])),
                Unclaimed::Anonymous,
            ),
            (
                "A",
                entry(EnvFormat::Json, Some(&["B"])),
                Unclaimed::NotExported,
            ),
            (
                "A",
                entry(EnvFormat::Json, Some(&["A"])),
                Unclaimed::MultiValueLabel(EnvFormat::Json),
            ),
            ("A", entry(EnvFormat::Raw, None), Unclaimed::NotInOutput),
        ];

        for (name, command, why) in cases {
            assert_eq!(unclaimed(name, &command), why, "{name} {command:?}");
        }
    }

    /// A command entry whose command is `text`.
    fn running(key: &str, text: &str, format: EnvFormat) -> EnvVar {
        EnvVar {
            key: key.to_owned(),
            value: EnvValue::Command(EnvCommand {
                command: text.to_owned(),
                format,
                shell: false,
                exports: None,
            }),
        }
    }

    fn shell(key: &str, text: &str, format: EnvFormat) -> EnvVar {
        let mut var = running(key, text, format);
        if let EnvValue::Command(command) = &mut var.value {
            command.shell = true;
        }
        var
    }

    /// What the callback was asked for one entry.
    struct Asked {
        band: String,
        key: String,
        command: String,
        visible: Vec<(String, String)>,
    }

    /// A resolution under [`Lookups::Run`] and the calls it made, in order.
    struct Ran {
        answer: Result<ScopeEnv, ResolutionError>,
        calls: Vec<Asked>,
    }

    impl Ran {
        fn env(&self) -> &ScopeEnv {
            self.answer.as_ref().expect("a scope")
        }

        fn error(&self) -> &ResolutionError {
            self.answer.as_ref().expect_err("a failure")
        }

        fn keys(&self) -> Vec<&str> {
            self.calls.iter().map(|call| call.key.as_str()).collect()
        }

        /// What the entry of `key` saw under `name`.
        fn seen(&self, key: &str, name: &str) -> Option<&str> {
            let call = self.calls.iter().find(|call| call.key == key);
            call.expect("a call")
                .visible
                .iter()
                .find(|(held, _)| held == name)
                .map(|(_, value)| value.as_str())
        }
    }

    /// Resolves under [`Lookups::Run`], answering each entry with the output `outputs` holds for its key.
    fn ran(bands: &EnvBands, identity: &Identity, outputs: &[(&str, &[(&str, &str)])]) -> Ran {
        let mut calls = Vec::new();
        let answer = resolve(bands, identity, Lookups::Run, &mut |request| {
            calls.push(Asked {
                band: request.band.to_owned(),
                key: request.key.to_owned(),
                command: request.entry.command.clone(),
                visible: request.visible.to_vec(),
            });
            let (_, output) = outputs
                .iter()
                .find(|(key, _)| *key == request.key)
                .expect("an output for the entry");
            Ok(output
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect())
        });
        Ran { answer, calls }
    }

    fn shell_reference(key: &str, name: &str) -> ResolutionError {
        ResolutionError::ShellReference {
            band: "env.feature.vars".to_owned(),
            key: key.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn a_raw_entrys_value_is_claimed_under_its_key() {
        let bands = bands(
            Vec::new(),
            vec![
                literal("PATH_OF", "secret/${WINTER_ENV}"),
                running("TOKEN", "vault read ${PATH_OF}", EnvFormat::Raw),
            ],
        );

        let run = ran(&bands, &alpha_identity(), &[("TOKEN", &[("TOKEN", "t-1")])]);

        assert_eq!(value(run.env(), "TOKEN"), Some("t-1"));
        assert_eq!(run.keys(), ["TOKEN"]);
        // The request carries the entry as declared, and what it references among what it sees.
        assert_eq!(run.calls[0].band, "env.feature.vars");
        assert_eq!(run.calls[0].command, "vault read ${PATH_OF}");
        assert_eq!(run.seen("TOKEN", "PATH_OF"), Some("secret/alpha"));
        assert_eq!(run.seen("TOKEN", "WINTER_PORT_BASE"), Some("4020"));
    }

    #[test]
    fn a_dotenv_entrys_names_are_claimed_and_read_by_a_later_literal() {
        let bands = bands(
            Vec::new(),
            vec![
                running("DB", "print-db", EnvFormat::Dotenv),
                literal("URL", "${DB_USER}@${DB_HOST}"),
            ],
        );

        let run = ran(
            &bands,
            &alpha_identity(),
            &[("DB", &[("DB_USER", "app"), ("DB_HOST", "db")])],
        );

        assert_eq!(
            band_vars(run.env()),
            [("URL", "app@db"), ("DB_USER", "app"), ("DB_HOST", "db")]
        );
    }

    #[test]
    fn an_entry_referencing_an_imported_name_runs_after_the_import() {
        let bands = bands(
            Vec::new(),
            vec![
                running("LOGIN", "login ${DB_USER}", EnvFormat::Raw),
                running("DB", "print-db", EnvFormat::Json),
            ],
        );

        let run = ran(
            &bands,
            &alpha_identity(),
            &[("LOGIN", &[("LOGIN", "ok")]), ("DB", &[("DB_USER", "app")])],
        );

        assert_eq!(run.keys(), ["DB", "LOGIN"]);
        assert_eq!(run.seen("LOGIN", "DB_USER"), Some("app"));
        assert_eq!(value(run.env(), "LOGIN"), Some("ok"));
    }

    #[test]
    fn an_output_name_a_higher_literal_declares_is_dropped() {
        let bands = bands(
            vec![running("_IMPORT", "print", EnvFormat::Dotenv)],
            vec![literal("COPY", "${A}"), literal("A", "literal")],
        );

        let run = ran(&bands, &alpha_identity(), &[("_IMPORT", &[("A", "out")])]);

        assert_eq!(
            band_vars(run.env()),
            [("COPY", "literal"), ("A", "literal")]
        );
    }

    #[test]
    fn an_output_name_a_lower_literal_declares_is_replaced() {
        let bands = bands(
            vec![literal("A", "literal")],
            vec![running("IMPORT", "print", EnvFormat::Dotenv)],
        );

        let run = ran(&bands, &alpha_identity(), &[("IMPORT", &[("A", "out")])]);

        assert_eq!(band_vars(run.env()), [("A", "out")]);
    }

    #[test]
    fn of_two_commands_the_higher_entry_holds_a_name_whichever_ran_first() {
        let bands = bands(
            Vec::new(),
            vec![
                running("LOW", "print ${READY}", EnvFormat::Dotenv),
                running("HIGH", "print", EnvFormat::Dotenv),
                literal("READY", "yes"),
            ],
        );

        let run = ran(
            &bands,
            &alpha_identity(),
            &[
                ("LOW", &[("A", "low"), ("B", "low")]),
                ("HIGH", &[("A", "high")]),
            ],
        );

        assert_eq!(run.keys(), ["HIGH", "LOW"]);
        // `A` was accepted before `B`.
        assert_eq!(
            band_vars(run.env()),
            [("READY", "yes"), ("A", "high"), ("B", "low")]
        );
    }

    #[test]
    fn a_workspace_entry_sees_its_own_bands_claim_of_a_name_a_feature_command_replaced() {
        let bands = bands(
            vec![
                literal("A", "workspace"),
                running("SEEN", "print ${A} ${WINTER_ENV} ${LATE}", EnvFormat::Raw),
                literal("LATE", "late"),
            ],
            vec![
                running("IMPORT", "print", EnvFormat::Dotenv),
                literal("OWN", "feature"),
            ],
        );

        let run = ran(
            &bands,
            &alpha_identity(),
            &[
                ("SEEN", &[("SEEN", "seen")]),
                ("IMPORT", &[("A", "feature"), ("EXTRA", "extra")]),
            ],
        );

        assert_eq!(run.keys(), ["IMPORT", "SEEN"]);
        assert_eq!(run.seen("SEEN", "A"), Some("workspace"));
        for name in ["EXTRA", "OWN", "WINTER_PORT_BASE"] {
            assert_eq!(run.seen("SEEN", name), None, "{name}");
        }
        assert_eq!(value(run.env(), "A"), Some("feature"));
    }

    #[test]
    fn an_entry_that_read_a_lower_literal_keeps_it_when_a_command_replaces_the_key() {
        let bands = bands(
            vec![literal("A", "literal")],
            vec![
                literal("EARLY", "${A}"),
                running("IMPORT", "print", EnvFormat::Dotenv),
                literal("LATE", "${A}"),
            ],
        );

        let run = ran(&bands, &alpha_identity(), &[("IMPORT", &[("A", "out")])]);

        assert_eq!(value(run.env(), "EARLY"), Some("literal"));
        assert_eq!(value(run.env(), "LATE"), Some("out"));
        assert_eq!(value(run.env(), "A"), Some("out"));
    }

    #[test]
    fn a_halt_says_why_a_command_that_ran_left_a_name_unclaimed() {
        let mut excluded = running("RAW_OUT", "print", EnvFormat::Raw);
        if let EnvValue::Command(command) = &mut excluded.value {
            command.exports = Some(Vec::new());
        }
        let bands = bands(
            Vec::new(),
            vec![
                excluded,
                running("DOTENV", "print", EnvFormat::Dotenv),
                running("JSON", "print", EnvFormat::Json),
                running("SILENT", "print", EnvFormat::Raw),
                literal("A", "${RAW_OUT}"),
                literal("B", "${DOTENV}"),
                literal("C", "${JSON}"),
                literal("D", "${SILENT}"),
            ],
        );
        let unclaimed = |key, name: &str, why| {
            let name = name.to_owned();
            line(
                "env.feature.vars",
                key,
                UnresolvedCause::Unclaimed { name, why },
            )
        };

        let run = ran(
            &bands,
            &alpha_identity(),
            &[
                ("RAW_OUT", &[]),
                ("DOTENV", &[("X", "1")]),
                ("JSON", &[("Y", "2")]),
                ("SILENT", &[]),
            ],
        );

        assert_eq!(
            run.error(),
            &ResolutionError::Unresolved(vec![
                unclaimed("A", "RAW_OUT", Unclaimed::NotExported),
                unclaimed("B", "DOTENV", Unclaimed::MultiValueLabel(EnvFormat::Dotenv)),
                unclaimed("C", "JSON", Unclaimed::MultiValueLabel(EnvFormat::Json)),
                unclaimed("D", "SILENT", Unclaimed::NotInOutput),
            ])
        );
        assert_eq!(run.keys(), ["RAW_OUT", "DOTENV", "JSON", "SILENT"]);
    }

    #[test]
    fn a_shell_entry_waits_for_an_import_that_is_still_pending() {
        let bands = bands(
            Vec::new(),
            vec![
                shell("USE", "echo ${DB_USER}", EnvFormat::Raw),
                shell("OTHER", "echo ${READY}", EnvFormat::Raw),
                running("DB", "print ${READY}", EnvFormat::Dotenv),
                literal("READY", "yes"),
            ],
        );
        let outputs: &[(&str, &[(&str, &str)])] =
            &[("DB", &[("OTHER_NAME", "x")]), ("OTHER", &[("OTHER", "o")])];

        // `DB` imports no `DB_USER`, so `USE` never runs, and `OTHER` runs only after `DB`.
        let run = ran(&bands, &alpha_identity(), outputs);

        assert_eq!(run.keys(), ["DB", "OTHER"]);
        assert!(matches!(run.error(), ResolutionError::Unresolved(_)));
    }

    #[test]
    fn a_shell_entry_referencing_an_imported_name_is_refused_before_it_runs() {
        let consumer = shell("USE", "echo ${TOKEN}", EnvFormat::Raw);
        let import = running("_a", "print", EnvFormat::Dotenv);
        let shell_import = shell("_a", "print", EnvFormat::Json);
        // The import waits a round for `DEP` in the last two cases.
        let waiting = running("_a", "print ${DEP}", EnvFormat::Json);
        let dep = running("DEP", "print", EnvFormat::Raw);
        let cases = [
            vec![import.clone(), consumer.clone()],
            vec![consumer.clone(), import],
            vec![consumer.clone(), shell_import.clone()],
            vec![shell_import, consumer.clone()],
            vec![consumer.clone(), waiting.clone(), dep.clone()],
            vec![consumer, dep, waiting],
        ];

        for mut entries in cases {
            entries.insert(0, literal("TOKEN", "literal"));
            let bands = bands(Vec::new(), entries);

            let run = ran(
                &bands,
                &alpha_identity(),
                &[("_a", &[("TOKEN", "out")]), ("DEP", &[("DEP", "dep")])],
            );

            assert_eq!(run.error(), &shell_reference("USE", "TOKEN"));
            assert!(!run.keys().contains(&"USE"), "{:?}", run.keys());
        }
    }

    #[test]
    fn a_shell_entry_referencing_a_raw_commands_key_is_refused() {
        let bands = bands(
            Vec::new(),
            vec![
                running("TOKEN", "print", EnvFormat::Raw),
                shell("USE", "echo ${TOKEN}", EnvFormat::Raw),
            ],
        );

        let run = ran(&bands, &alpha_identity(), &[("TOKEN", &[("TOKEN", "out")])]);

        assert_eq!(run.error(), &shell_reference("USE", "TOKEN"));
        assert_eq!(run.keys(), ["TOKEN"]);
    }

    #[test]
    fn a_shell_entry_may_reference_a_key_whose_command_output_was_dropped() {
        let bands = bands(
            vec![running("_IMPORT", "print", EnvFormat::Dotenv)],
            vec![
                shell("USE", "echo ${A}", EnvFormat::Raw),
                literal("A", "literal"),
            ],
        );

        let run = ran(
            &bands,
            &alpha_identity(),
            &[("_IMPORT", &[("A", "out")]), ("USE", &[("USE", "ok")])],
        );

        assert_eq!(value(run.env(), "USE"), Some("ok"));
        assert_eq!(run.seen("USE", "A"), Some("literal"));
    }

    #[test]
    fn two_shell_imports_that_reference_something_do_not_hold_each_other_back() {
        let bands = bands(
            Vec::new(),
            vec![
                shell("_a", "print ${WINTER_ENV}", EnvFormat::Json),
                shell("_b", "print ${WINTER_ENV}", EnvFormat::Json),
            ],
        );

        let run = ran(
            &bands,
            &alpha_identity(),
            &[("_a", &[("A", "1")]), ("_b", &[("B", "2")])],
        );

        assert_eq!(band_vars(run.env()), [("B", "2"), ("A", "1")]);
        assert_eq!(run.keys(), ["_b", "_a"]);
    }

    #[test]
    fn shell_entries_run_after_the_others_in_precedence_order() {
        // `SECOND` keeps the first place in effective order and ranks above `FIRST`.
        let bands = bands(
            vec![
                literal("SECOND", "replaced"),
                shell("FIRST", "echo", EnvFormat::Raw),
            ],
            vec![
                shell("SECOND", "echo", EnvFormat::Raw),
                running("PLAIN", "print", EnvFormat::Raw),
            ],
        );

        let run = ran(
            &bands,
            &alpha_identity(),
            &[("FIRST", &[]), ("SECOND", &[]), ("PLAIN", &[])],
        );

        assert_eq!(run.keys(), ["PLAIN", "FIRST", "SECOND"]);
    }

    #[test]
    fn a_shell_entry_held_back_by_an_import_that_never_resolves_is_withheld() {
        let bands = bands(
            Vec::new(),
            vec![
                shell("USE", "echo ${WINTER_ENV}", EnvFormat::Raw),
                running("DB", "print ${NOPE}", EnvFormat::Dotenv),
            ],
        );
        let nope = UnresolvedCause::Undefined {
            name: "NOPE".to_owned(),
        };

        let run = ran(&bands, &alpha_identity(), &[]);

        assert_eq!(
            run.error(),
            &ResolutionError::Unresolved(vec![
                line("env.feature.vars", "DB", nope),
                line("env.feature.vars", "USE", UnresolvedCause::ShellWithheld),
            ])
        );
        assert!(run.keys().is_empty());
    }

    #[test]
    fn a_shell_entry_that_references_nothing_runs_while_an_import_is_pending() {
        let bands = bands(
            Vec::new(),
            vec![
                shell("USE", "echo", EnvFormat::Raw),
                running("DB", "print ${NOPE}", EnvFormat::Dotenv),
            ],
        );

        let run = ran(&bands, &alpha_identity(), &[("USE", &[("USE", "ok")])]);

        assert_eq!(run.keys(), ["USE"]);
    }

    #[test]
    fn a_pending_raw_command_holds_no_shell_entry_back() {
        let bands = bands(
            Vec::new(),
            vec![
                shell("USE", "echo ${WINTER_ENV}", EnvFormat::Raw),
                running("STUCK", "print ${NOPE}", EnvFormat::Raw),
            ],
        );

        let run = ran(&bands, &alpha_identity(), &[("USE", &[("USE", "ok")])]);

        assert_eq!(run.keys(), ["USE"]);
    }

    #[test]
    fn a_failed_lookup_ends_the_resolution_and_nothing_later_is_attempted() {
        let bands = bands(
            Vec::new(),
            vec![
                running("A", "print", EnvFormat::Raw),
                running("B", "print", EnvFormat::Raw),
            ],
        );
        let failure = LookupError {
            band: "env.feature.vars".to_owned(),
            key: "A".to_owned(),
            command: "print".into(),
            cwd: Path::new("/ws").into(),
            failure: LookupFailure::Timeout,
        };
        let mut calls = 0;

        let answer = resolve(&bands, &alpha_identity(), Lookups::Run, &mut |_| {
            calls += 1;
            Err(failure.clone())
        });

        assert_eq!(answer, Err(ResolutionError::Lookup(failure)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_command_whose_template_does_not_render_never_runs() {
        let token = bands(
            Vec::new(),
            vec![shell("A", "echo ${HOME:-x}", EnvFormat::Raw)],
        );
        let offset = bands(
            Vec::new(),
            vec![running("A", "print ${WINTER_ENV+1}", EnvFormat::Raw)],
        );

        assert_eq!(
            ran(&token, &alpha_identity(), &[]).error(),
            &ResolutionError::Token {
                band: "env.feature.vars".to_owned(),
                key: "A".to_owned(),
                token: "${HOME:-x}".to_owned(),
            }
        );
        assert_eq!(
            ran(&offset, &alpha_identity(), &[]).error(),
            &ResolutionError::Offset {
                band: "env.feature.vars".to_owned(),
                key: "A".to_owned(),
                name: "WINTER_ENV".to_owned(),
                offset: "1".to_owned(),
            }
        );
    }
}
