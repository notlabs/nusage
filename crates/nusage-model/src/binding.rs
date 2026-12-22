//! The public value of a parameter, independent of the spelling in a Nu signature.

use crate::{Param, ParamKind, ParamUsage, Value, value_from_text};

impl Param {
    /// Usage accepts these exact spellings in boolean defaults and environment values.
    pub const TRUE_FALLBACKS: [&'static str; 4] = ["1", "true", "True", "TRUE"];

    /// Whether a `bool_value` switch needs a tri-state `oneof<bool, nothing>` Nu parameter because omission (truthy default, env, `default_if`, or `required`) differs from explicit `false`.
    /// Otherwise Nu's native switch `--flag` accepts bare `--flag`, `--flag=true`, and `--flag=false`.
    pub fn flag_needs_tristate_bool_value(flag: &usage::SpecFlag) -> bool {
        flag.bool_value
            && flag.arg.is_none()
            && !flag.count
            && (flag.required
                || !flag.default_if.is_empty()
                || flag.env_names().next().is_some()
                || flag
                    .default
                    .first()
                    .is_some_and(|s| Self::TRUE_FALLBACKS.contains(&s.as_str())))
    }

    /// [`Self::flag_needs_tristate_bool_value`] for a modeled parameter.
    pub fn needs_tristate_bool_value(&self) -> bool {
        self.kind == ParamKind::Switch
            && matches!(&self.usage, Some(ParamUsage::Flag(flag)) if Self::flag_needs_tristate_bool_value(flag))
    }

    /// A flag's value can be mandatory even when the flag itself is optional.
    pub fn required(&self) -> bool {
        match &self.usage {
            Some(ParamUsage::Arg(arg)) => arg.required,
            Some(ParamUsage::Flag(flag)) => flag.required,
            None => false,
        }
    }

    /// A declared fallback can satisfy a presence requirement.
    /// Zero and empty lists also occur as the representation of an absent parameter.
    pub fn has_declared_default(&self) -> bool {
        match &self.usage {
            Some(ParamUsage::Flag(flag)) => {
                !flag.default.is_empty() || flag.arg.iter().any(|arg| !arg.default.is_empty())
            }
            _ => self.default.is_some(),
        }
    }

    /// A variadic parameter always contributes a list, even when empty.
    pub fn is_list(&self) -> bool {
        matches!(self.kind, ParamKind::Rest | ParamKind::Repeated)
    }

    /// Type of the field the handler receives after applying defaults.
    pub fn bound_type(&self) -> String {
        let ty = self.ty.as_str();
        let bare_value_optional = matches!(
            &self.usage,
            Some(ParamUsage::Flag(flag)) if flag.value_optional && flag.default_missing.is_none()
        );
        if self.is_list() {
            format!("list<{ty}>")
        } else if matches!(self.kind, ParamKind::Optional | ParamKind::Valued)
            && (bare_value_optional || (!self.required() && self.default.is_none()))
        {
            format!("oneof<{ty}, nothing>")
        } else {
            ty.to_string()
        }
    }

    /// The value declaration, including that of a valued flag.
    pub fn argument(&self) -> Option<&usage::SpecArg> {
        match self.usage.as_ref()? {
            ParamUsage::Arg(arg) => Some(arg),
            ParamUsage::Flag(flag) => flag.arg.as_ref(),
        }
    }

    /// A finite constraint. Suggestions and dynamic providers are open sets.
    pub fn static_choices(&self) -> Option<&usage::SpecChoices> {
        self.argument()?
            .choices
            .as_ref()
            .filter(|c| c.strict && c.run.is_none())
    }

    /// All accepted spellings, including hidden aliases.
    /// A saved integer cannot distinguish `01` from `1`, so compare it in the declared type.
    pub fn choice_values(&self, choices: &usage::SpecChoices, raw: bool) -> Vec<Value> {
        self.spelled_choices(choices, raw)
            .map(|(_, value)| value)
            .collect()
    }

    /// Each accepted spelling, with the value it stands for.
    pub(crate) fn spelled_choices<'a>(
        &'a self,
        choices: &'a usage::SpecChoices,
        raw: bool,
    ) -> impl Iterator<Item = (&'a str, Value)> {
        let aliases = choices
            .details
            .iter()
            .flat_map(|d| d.aliases.iter().map(|a| &a.value));
        choices
            .choices
            .iter()
            .chain(aliases)
            .filter_map(move |word| {
                let value = if !raw && self.task_types.is_empty() {
                    value_from_text(word, &self.ty).ok()?
                } else {
                    Value::string(word, nu_protocol::Span::unknown())
                };
                Some((word.as_str(), value))
            })
    }

    /// An optional list may also be empty.
    pub fn minimum_items(&self) -> usize {
        self.list_bounds()
            .0
            .unwrap_or_default()
            .max(usize::from(self.required()))
    }

    /// Usage can bind a supplied false environment value as a count of zero.
    /// Only a required flag with no fallback proves at least one occurrence.
    pub fn minimum_count(&self) -> i64 {
        i64::from(self.required() && !self.has_declared_default() && self.env_names().is_empty())
    }

    /// Usage's lookup order, including fallback and deprecated names.
    pub fn env_names(&self) -> Vec<&str> {
        match &self.usage {
            Some(ParamUsage::Arg(arg)) if !self.clause => arg.env_names().collect(),
            Some(ParamUsage::Flag(flag)) => flag.env_names().collect(),
            _ => Vec::new(),
        }
    }

    /// Whether a CLI flag spelling (`--json`, `-j`, or a bare long/short/hidden alias) names this flag parameter.
    pub fn matches_flag_name(&self, selector: &str) -> bool {
        let bare = selector.trim_start_matches('-');
        let single = (bare.chars().count() == 1).then(|| bare.chars().next().unwrap());
        if self.long.as_deref() == Some(bare) || single.is_some_and(|c| self.short == Some(c)) {
            return true;
        }
        if let Some(ParamUsage::Flag(flag)) = &self.usage {
            return flag
                .long
                .iter()
                .chain(&flag.hidden_aliases)
                .any(|long| long == bare)
                || single.is_some_and(|c| {
                    flag.short
                        .iter()
                        .chain(&flag.hidden_short_aliases)
                        .any(|&short| short == c)
                });
        }
        false
    }

    /// Bounds that survive flattening to a single list.
    pub fn list_bounds(&self) -> (Option<usize>, Option<usize>) {
        if let Some(ParamUsage::Flag(flag)) = &self.usage
            && flag.var
        {
            return match flag.arg.as_ref().filter(|arg| arg.var) {
                Some(arg) => {
                    let min = match (flag.var_min, arg.var_min) {
                        (Some(f), Some(a)) => Some(f.saturating_mul(a)),
                        (Some(f), None) => Some(f),
                        (None, Some(a)) => Some(a),
                        (None, None) => None,
                    };
                    let max = match (flag.var_max, arg.var_max) {
                        (Some(f), Some(a)) => Some(f.saturating_mul(a)),
                        _ => None,
                    };
                    (min, max)
                }
                None => {
                    let arg = flag.arg.as_ref();
                    (
                        flag.var_min.or_else(|| arg.and_then(|a| a.var_min)),
                        flag.var_max.or_else(|| arg.and_then(|a| a.var_max)),
                    )
                }
            };
        }
        self.argument()
            .filter(|arg| arg.var)
            .map(|arg| (arg.var_min, arg.var_max))
            .unwrap_or_default()
    }
}
