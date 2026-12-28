//! One projection of a command to `$usage`, for concrete values and generated Nu expressions.

mod generated;
pub(crate) use generated::{clause_checks, clause_param, script_bindings, script_params};

use nu_protocol::{Record, Span, Value};
use nusage_model::{Command, Param};
use nusage_nu::Expr;
use serde_json::{Map, Value as Json};

type Fields<T> = Vec<(String, T)>;

pub(crate) fn usage_json(
    script: &std::path::Path,
    record: &Value,
) -> Result<Map<String, Json>, nusage_spec::Diagnostic> {
    let json = nusage_plugin::value::to_json(record)
        .map_err(|err| nusage_spec::Diagnostic::new(script, err.to_string()))?;
    let Json::Object(fields) = json else {
        unreachable!("script bindings are records")
    };
    Ok(fields)
}

pub(crate) struct Usage<T> {
    cmd: Vec<String>,
    pub args: Fields<T>,
    pub flags: Fields<T>,
    pub clause: Option<(String, T)>,
    pub external: Option<Vec<String>>,
}

impl<T> Usage<T> {
    pub fn bind<E>(
        command: &Command,
        arg: impl FnMut(&Param) -> Result<T, E>,
        flag: impl FnMut(&Param) -> Result<T, E>,
    ) -> Result<Self, E> {
        fn fields<T, E>(
            params: &[Param],
            mut bind: impl FnMut(&Param) -> Result<T, E>,
        ) -> Result<Fields<T>, E> {
            params
                .iter()
                .filter(|p| !p.clause)
                .map(|p| Ok((p.key.clone(), bind(p)?)))
                .collect()
        }
        Ok(Self {
            cmd: command.path.words().to_vec(),
            args: fields(&command.positionals, arg)?,
            flags: fields(&command.flags, flag)?,
            clause: None,
            external: command.usage.external_subcommand.then(Vec::new),
        })
    }

    fn finish(self, literal: impl Fn(Value) -> T, record: impl Fn(Fields<T>) -> T) -> T {
        let words = |words: Vec<String>| {
            let span = Span::unknown();
            literal(Value::list(
                words.into_iter().map(|s| Value::string(s, span)).collect(),
                span,
            ))
        };
        let mut fields = vec![
            ("cmd".into(), words(self.cmd)),
            ("args".into(), record(self.args)),
            ("flags".into(), record(self.flags)),
        ];
        if let Some(clause) = self.clause {
            fields.push(("clauses".into(), record(vec![clause])));
        }
        if let Some(external) = self.external {
            fields.push(("external".into(), words(external)));
        }
        record(fields)
    }
}

impl Usage<Expr> {
    pub fn expression(self) -> Expr {
        self.finish(Expr::Literal, Expr::Record)
    }
}

impl Usage<Value> {
    /// Only the outer list repeats.
    /// Both sections follow the same declaration and conversion rules as ordinary arguments and flags.
    pub fn row(
        command: &Command,
        mut bind: impl FnMut(&str, &Param) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let span = Span::unknown();
        let mut row = Record::new();
        for (section, params) in [("args", &command.positionals), ("flags", &command.flags)] {
            let mut fields = Record::new();
            for param in params.iter().filter(|p| p.clause) {
                fields.push(param.key.clone(), bind(section, param)?);
            }
            row.push(section, Value::record(fields, span));
        }
        Ok(Value::record(row, span))
    }

    pub fn value(self) -> Value {
        self.finish(std::convert::identity, |fields| {
            Value::record(Record::from_iter(fields), Span::unknown())
        })
    }
}
