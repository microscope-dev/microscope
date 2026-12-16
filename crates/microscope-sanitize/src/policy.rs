//! Shared wire DTOs and compiler for remote [`SanitizerPolicyDirective`]s,
//! used by both fleet agents and workstation capture uploads.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::{Action, Builtin, HashKey, Rule, RuleSpec, Sanitizer};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizerRuleDirective {
    pub name: String,
    pub fields: Vec<String>,
    pub pattern: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizerPolicyDirective {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_builtins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<SanitizerRuleDirective>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_key: Option<String>,
}

/// Org-wide sanitizer plus per-project sanitizers keyed by lowercase project name.
pub type BuiltSanitizers = (Arc<Sanitizer>, BTreeMap<String, Arc<Sanitizer>>);

fn resolve_builtins(
    disable_builtins: &[Builtin],
    remote: Option<&SanitizerPolicyDirective>,
) -> Result<Vec<Builtin>, String> {
    let mut builtins: Vec<Builtin> = Builtin::DEFAULT
        .iter()
        .copied()
        .filter(|b| !disable_builtins.contains(b))
        .collect();
    if let Some(rem) = remote {
        for name in &rem.enabled_builtins {
            let b = name
                .parse::<Builtin>()
                .map_err(|e| format!("unknown builtin rule {name:?}: {e}"))?;
            if !disable_builtins.contains(&b) && !builtins.contains(&b) {
                builtins.push(b);
            }
        }
    }
    Ok(builtins)
}

fn resolve_hash_key(
    remote: Option<&SanitizerPolicyDirective>,
    default_key: &[u8],
) -> Result<Vec<u8>, String> {
    match remote.and_then(|r| r.hash_key.as_deref()) {
        Some(b64) => {
            let decoded = URL_SAFE_NO_PAD
                .decode(b64)
                .map_err(|e| format!("invalid base64 hash_key: {e}"))?;
            if decoded.is_empty() {
                return Err("empty sanitizer hash_key".to_owned());
            }
            Ok(decoded)
        }
        None => Ok(default_key.to_vec()),
    }
}

fn compile_directive_rule(rule: &SanitizerRuleDirective) -> Result<RuleSpec, String> {
    let action = Action::parse(&rule.action).ok_or_else(|| {
        format!(
            "unknown sanitizer action {:?} on rule {:?}",
            rule.action, rule.name
        )
    })?;
    let spec = RuleSpec {
        name: rule.name.clone(),
        fields: rule.fields.clone(),
        pattern: rule.pattern.clone(),
        action,
    };
    Rule::new(&spec).map_err(|e| format!("invalid rule {:?}: {e}", rule.name))?;
    Ok(spec)
}

fn compile_specs(specs: &[RuleSpec]) -> Result<Vec<Rule>, String> {
    specs
        .iter()
        .map(|spec| Rule::new(spec).map_err(|e| format!("invalid rule {:?}: {e}", spec.name)))
        .collect()
}

/// Builds an org-wide [`Sanitizer`] and per-project overrides from local rules
/// merged with an optional remote [`SanitizerPolicyDirective`].
pub fn build_policy_sanitizers(
    disable_builtins: &[Builtin],
    local_rules: &[RuleSpec],
    remote: Option<&SanitizerPolicyDirective>,
    default_hash_key: &[u8],
) -> Result<BuiltSanitizers, String> {
    let builtins = resolve_builtins(disable_builtins, remote)?;
    let key_bytes = resolve_hash_key(remote, default_hash_key)?;

    let mut org_specs: Vec<RuleSpec> = local_rules.to_vec();
    let mut per_project_specs: BTreeMap<String, Vec<RuleSpec>> = BTreeMap::new();
    if let Some(rem) = remote {
        for r in &rem.rules {
            let spec = compile_directive_rule(r)?;
            if let Some(proj) = &r.project {
                per_project_specs
                    .entry(proj.to_ascii_lowercase())
                    .or_default()
                    .push(spec);
            } else {
                org_specs.push(spec);
            }
        }
    }

    let org_sanitizer = Arc::new(Sanitizer::new(
        &builtins,
        compile_specs(&org_specs)?,
        HashKey::new(&key_bytes),
    ));

    let mut project_sanitizers = BTreeMap::new();
    for (proj_key, extra_specs) in per_project_specs {
        let mut combined = org_specs.clone();
        combined.extend(extra_specs);
        project_sanitizers.insert(
            proj_key,
            Arc::new(Sanitizer::new(
                &builtins,
                compile_specs(&combined)?,
                HashKey::new(&key_bytes),
            )),
        );
    }

    Ok((org_sanitizer, project_sanitizers))
}

/// Builds a single [`Sanitizer`] for a target project from a remote
/// [`SanitizerPolicyDirective`].
pub fn build_project_sanitizer(
    policy: &SanitizerPolicyDirective,
    project_name: &str,
    default_hash_key: &[u8],
) -> Result<Sanitizer, String> {
    let builtins = resolve_builtins(&[], Some(policy))?;
    let key_bytes = resolve_hash_key(Some(policy), default_hash_key)?;

    let mut custom = Vec::new();
    for rule in &policy.rules {
        let applies = rule
            .project
            .as_deref()
            .is_none_or(|p| p.eq_ignore_ascii_case(project_name));
        if !applies {
            continue;
        }
        let spec = compile_directive_rule(rule)?;
        custom.push(Rule::new(&spec).map_err(|e| format!("invalid rule {:?}: {e}", spec.name))?);
    }

    Ok(Sanitizer::new(&builtins, custom, HashKey::new(&key_bytes)))
}
