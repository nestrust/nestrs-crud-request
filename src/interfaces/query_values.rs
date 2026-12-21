use super::ParsedRequestParams;
use crate::exceptions::RequestQueryException;
use serde_json::Value;
use std::collections::BTreeMap;

/// Effective page and row bounds for storage adapters with signed SQL limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pagination {
    pub page: i64,
    pub limit: Option<i64>,
    pub offset: i64,
}

impl ParsedRequestParams {
    /// Resolve a route parameter by its configured field. Client filters never supply an ID.
    pub fn param(&self, field: &str) -> Option<&Value> {
        self.paramsFilter
            .iter()
            .find(|filter| filter.field == field)?
            .value
            .as_ref()
    }

    /// Resolve getTake/getSkip precedence, rejecting offsets that cannot be bound as i64.
    pub fn pagination(
        &self,
        default_limit: Option<usize>,
        max_limit: Option<usize>,
    ) -> Result<Pagination, RequestQueryException> {
        let integer = |value: f64| {
            if value >= 0.0 && value < i64::MAX as f64 && value.fract() == 0.0 {
                Ok(value as i64)
            } else {
                Err(RequestQueryException::new(
                    "Pagination values must be nonnegative integers",
                ))
            }
        };
        let configured = |value| {
            i64::try_from(value).map_err(|_| RequestQueryException::new("Limit is out of range"))
        };
        let cap = max_limit.filter(|n| *n > 0).map(configured).transpose()?;
        let limit = self
            .limit
            .map(integer)
            .transpose()?
            .filter(|n| *n > 0)
            .or(default_limit
                .filter(|n| *n > 0)
                .map(configured)
                .transpose()?)
            .map(|n| cap.map_or(n, |max| n.min(max)))
            .or(cap);
        let page = self.page.map(integer).transpose()?.filter(|n| *n > 0);
        let offset = self.offset.map(integer).transpose()?.unwrap_or_default();
        let offset = match (limit, page) {
            (Some(n), Some(p)) => n
                .checked_mul(p - 1)
                .ok_or_else(|| RequestQueryException::new("Offset is out of range"))?,
            _ => offset,
        };
        Ok(Pagination {
            page: limit.map_or(1, |n| (offset / n).saturating_add(1)),
            limit,
            offset,
        })
    }
}

/// Project a parsed search tree onto a domain-specific filter type.
/// The callbacks receive implicit equality, field comparisons and grouped expressions.
pub fn fold_search<T>(
    value: &Value,
    comparison: impl Fn(&str, &str, &Value) -> Result<T, RequestQueryException>,
    all: impl Fn(Vec<T>) -> T,
    any: impl Fn(Vec<T>) -> T,
) -> Result<T, RequestQueryException> {
    fn visit<T>(
        value: &Value,
        depth: usize,
        comparison: &impl Fn(&str, &str, &Value) -> Result<T, RequestQueryException>,
        all: &impl Fn(Vec<T>) -> T,
        any: &impl Fn(Vec<T>) -> T,
    ) -> Result<T, RequestQueryException> {
        if depth >= 12 {
            return Err(RequestQueryException::new("Filter is nested too deeply"));
        }
        let mut terms = Vec::new();
        for (field, operand) in value
            .as_object()
            .ok_or_else(|| RequestQueryException::new("Expected a filter object"))?
        {
            if matches!(field.as_str(), "$and" | "$or") {
                let children = operand
                    .as_array()
                    .ok_or_else(|| RequestQueryException::new("Expected a filter list"))?
                    .iter()
                    .map(|child| visit(child, depth + 1, comparison, all, any))
                    .collect::<Result<_, _>>()?;
                terms.push(if field == "$and" {
                    all(children)
                } else {
                    any(children)
                });
            } else if field.starts_with('$') {
                return Err(RequestQueryException::new("Unsupported filter group"));
            } else if let Some(operators) = operand.as_object() {
                if operators.is_empty() {
                    return Err(RequestQueryException::new("Expected a comparison operator"));
                }
                for (operator, rhs) in operators {
                    terms.push(comparison(field, operator, rhs)?);
                }
            } else {
                terms.push(comparison(field, "$eq", operand)?);
            }
        }
        Ok(all(terms))
    }
    visit(value, 0, &comparison, &all, &any)
}

/// Restrict stores with scalar lookups to conjunctions of distinct equalities.
pub fn equality_filters(value: &Value) -> Result<BTreeMap<&str, &Value>, RequestQueryException> {
    let mut result = BTreeMap::new();
    for (field, value) in equality_terms(value)? {
        if result.insert(field, value).is_some() {
            return Err(RequestQueryException::new("Repeated filter field"));
        }
    }
    Ok(result)
}

/// Preserve the order and repeated fields of a conjunction of equalities.
pub fn equality_terms(value: &Value) -> Result<Vec<(&str, &Value)>, RequestQueryException> {
    fn apply<'a>(
        value: &'a Value,
        depth: usize,
        result: &mut Vec<(&'a str, &'a Value)>,
    ) -> Result<(), RequestQueryException> {
        if depth >= 12 {
            return Err(RequestQueryException::new("Filter is nested too deeply"));
        }
        for (field, operand) in value
            .as_object()
            .ok_or_else(|| RequestQueryException::new("Expected a filter object"))?
        {
            if field == "$and" {
                for child in operand
                    .as_array()
                    .ok_or_else(|| RequestQueryException::new("Expected a filter list"))?
                {
                    apply(child, depth + 1, result)?;
                }
                continue;
            }
            if field.starts_with('$') {
                return Err(RequestQueryException::new(
                    "Filters support conjunctions only",
                ));
            }
            let value = match operand.as_object() {
                None => operand,
                Some(ops) if ops.len() == 1 && ops.contains_key("$eq") => &ops["$eq"],
                Some(_) => return Err(RequestQueryException::new("Filters support equality")),
            };
            result.push((field.as_str(), value));
        }
        Ok(())
    }

    let mut result = Vec::new();
    apply(value, 0, &mut result)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::QueryFilter;
    use serde_json::json;

    #[test]
    fn params_are_separate_from_search() {
        let mut query = ParsedRequestParams {
            search: Some(json!({"id":"from-search"})),
            ..Default::default()
        };
        assert_eq!(query.param("id"), None);
        query.paramsFilter.push(QueryFilter {
            field: "key".into(),
            operator: "$eq".into(),
            value: Some(json!("from-route")),
        });
        assert_eq!(query.param("key"), Some(&json!("from-route")));
    }

    #[test]
    fn page_limit_cap_offset_and_overflow() {
        let mut query = ParsedRequestParams {
            limit: Some(40.),
            page: Some(3.),
            offset: Some(9.),
            ..Default::default()
        };
        assert_eq!(
            query.pagination(Some(10), Some(25)).unwrap(),
            Pagination {
                page: 3,
                limit: Some(25),
                offset: 50
            }
        );
        query.page = Some(0.);
        query.limit = Some(0.);
        assert_eq!(
            query.pagination(Some(4), None).unwrap(),
            Pagination {
                page: 3,
                limit: Some(4),
                offset: 9
            }
        );
        assert_eq!(query.pagination(None, None).unwrap().limit, None);
        query.page = Some(3.);
        for limit in [-1., 0.5, f64::INFINITY, f64::NAN, (1_u64 << 62) as f64] {
            query.limit = Some(limit);
            assert!(query.pagination(None, None).is_err());
        }
    }

    #[test]
    fn equality_projection_rejects_ambiguous_or_unsupported_conditions() {
        let search = json!({"$and":[{"name":{"$eq":"Ada"}},{"deletedAt":null}]});
        let fields = equality_filters(&search).unwrap();
        assert_eq!(fields["name"], "Ada");
        assert!(fields["deletedAt"].is_null());
        for bad in [
            json!({"id":{"$ne":1}}),
            json!({"$or":[{"id":1}]}),
            json!({"$and":[{"id":1},{"id":2}]}),
        ] {
            assert!(equality_filters(&bad).is_err());
        }
    }
}

#[test]
fn ordered_terms_and_logical_groups_preserve_semantics() {
    use serde_json::json;
    let repeated = json!({"$and":[{"tag":null},{"tag":{"$eq":"b"}}]});
    let terms = equality_terms(&repeated).unwrap();
    assert_eq!(terms, vec![("tag", &Value::Null), ("tag", &json!("b"))]);
    assert!(equality_filters(&repeated).is_err());
    let fold = |v: &Value| {
        fold_search(
            v,
            |field, op, rhs| Ok(format!("{field}{op}{rhs}")),
            |terms| format!("({})", terms.join(" & ")),
            |terms| format!("({})", terms.join(" | ")),
        )
    };
    assert_eq!(
        fold(&json!({"$or":[{"id":1},{"id":{"$gt":2}}]})).unwrap(),
        "(((id$eq1) | (id$gt2)))"
    );
    assert!(fold(&json!({"$or":3})).is_err());
    assert!(fold(&json!({"id":{}})).is_err());
}
