//! Readable text for the index tools (the structured content carries the raw records).

use std::fmt::Write as _;

use serde_json::Value;

const MAX_ABSTRACT: usize = 600;
const MAX_PASSAGE: usize = 1000;
const MAX_AUTHORS: usize = 15;

fn str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// At most `limit` characters of `text`, on one line.
fn one_line(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

fn authors(paper: &Value) -> Option<String> {
    let names: Vec<String> = match paper.get("authors")? {
        Value::String(s) => s.split(',').map(|n| n.trim().to_string()).collect(),
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_str)
            .map(|n| n.trim().to_string())
            .collect(),
        _ => return None,
    };
    let names: Vec<String> = names.into_iter().filter(|n| !n.is_empty()).collect();
    if names.is_empty() {
        return None;
    }
    let more = names.len().saturating_sub(MAX_AUTHORS);
    let mut line = format!(
        "Authors: {}",
        names[..names.len().min(MAX_AUTHORS)].join("; ")
    );
    if more > 0 {
        let _ = write!(line, "; +{more} more");
    }
    Some(line)
}

fn dates(paper: &Value) -> Option<String> {
    let found: Vec<String> = [("createdDate", "created"), ("updateDate", "updated")]
        .iter()
        .filter_map(|(key, label)| Some(format!("{label} {}", str(paper, key)?)))
        .collect();
    (!found.is_empty()).then(|| format!("Dates: {}", found.join("; ")))
}

pub(super) fn papers(results: &[Value]) -> String {
    if results.is_empty() {
        return "(no results)".into();
    }
    results
        .iter()
        .map(|r| {
            let mut lines = vec![format!(
                "## [{}] {}",
                str(r, "primaryId").unwrap_or("missing-primary-id"),
                str(r, "title").unwrap_or("(untitled)")
            )];
            lines.extend(authors(r));
            lines.extend(dates(r));
            lines.push(one_line(
                str(r, "abstract").unwrap_or("(no abstract)"),
                MAX_ABSTRACT,
            ));
            if let Some(passage) = str(r, "passage") {
                lines.push(format!("Passage: {}", one_line(passage, MAX_PASSAGE)));
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn paper(paper: &Value) -> String {
    let mut lines = vec![
        format!("# {}", str(paper, "title").unwrap_or("(untitled)")),
        String::new(),
        format!("Paper ID: {}", str(paper, "paperId").unwrap_or("?")),
    ];
    if let Some(Value::Object(ids)) = paper.get("ids") {
        let ids: Vec<String> = ids
            .iter()
            .flat_map(|(namespace, values)| {
                values
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(move |v| format!("{namespace}:{v}"))
            })
            .collect();
        if !ids.is_empty() {
            lines.push(format!("IDs: {}", ids.join(", ")));
        }
    }
    lines.extend(authors(paper));
    if let Some(Value::Array(categories)) = paper.get("categories") {
        let names: Vec<&str> = categories.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            lines.push(format!("Categories: {}", names.join(", ")));
        }
    }
    lines.extend(dates(paper));
    lines.push(String::new());
    lines.push("## Abstract".into());
    lines.push(one_line(
        str(paper, "abstract").unwrap_or("(no abstract)"),
        usize::MAX,
    ));
    lines.join("\n")
}

pub(super) fn developer(results: &[Value]) -> String {
    if results.is_empty() {
        return "(no results)".into();
    }
    results
        .iter()
        .map(|r| {
            let id = str(r, "id").unwrap_or("?");
            let kind = id.split(':').next().unwrap_or_default();
            let mut lines = vec![format!(
                "## [{id}] ({kind}) {}",
                str(r, "title").unwrap_or("(untitled)")
            )];
            if let Some(url) = str(r, "url")
                && url != id
            {
                lines.push(url.into());
            }
            let body: Vec<&str> = r
                .get("passages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| str(p, "text"))
                .collect();
            lines.push(if body.is_empty() {
                "(no content)".into()
            } else {
                body.join("\n---\n")
            });
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn gov(results: &[Value]) -> String {
    if results.is_empty() {
        return "(no results)".into();
    }
    results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let position = r
                .get("position")
                .and_then(Value::as_u64)
                .unwrap_or(i as u64 + 1);
            let mut lines = vec![format!(
                "## {position}. {}",
                str(r, "title").unwrap_or("(untitled)")
            )];
            lines.extend(str(r, "url").map(str::to_string));
            lines.extend(str(r, "description").map(str::to_string));
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn evidence(statement: &Value) -> String {
    let labels: Vec<String> = statement
        .get("evidence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|e| {
            let kind = str(e, "kind").unwrap_or("untagged");
            let label = match kind {
                "experimental" => "Experimental",
                "large_scale_experimental" => "Experimental, large-scale",
                "author_statement" => "Author statement",
                "curator_inference" => "Curator inference",
                "by_similarity" => "Inferred from a related protein",
                "sequence_analysis" => "Predicted from sequence",
                "imported" => "Imported from another database",
                "untagged" => "No evidence tag",
                other => other,
            };
            match str(e, "paperId").or_else(|| str(e, "fromProtein")) {
                Some(source) => format!("{label} [{source}]"),
                None => label.to_string(),
            }
        })
        .collect();
    if labels.is_empty() {
        "No evidence tag".into()
    } else {
        labels.join("; ")
    }
}

fn statements(protein: &Value, key: &str) -> Vec<String> {
    let lines: Vec<String> = protein
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| {
            let text = str(s, "text").unwrap_or_default().trim_end_matches('.');
            format!("- {text}. {}", evidence(s))
        })
        .collect();
    if lines.is_empty() {
        vec!["- No statement in this entry.".into()]
    } else {
        lines
    }
}

pub(super) fn protein(asked: &str, data: &Value) -> String {
    let notice = str(data, "notice").unwrap_or_default();
    match (str(data, "match"), data.get("protein")) {
        (Some("found"), Some(p)) => {
            let mut lines = vec![
                format!(
                    "# {} ({}, {})",
                    str(p, "gene").unwrap_or_else(|| str(p, "name").unwrap_or("?")),
                    str(p, "accession").unwrap_or("?"),
                    str(p, "entryName").unwrap_or("?")
                ),
                str(p, "name").unwrap_or_default().to_string(),
                String::new(),
                "Subcellular location".into(),
            ];
            lines.extend(statements(p, "subcellularLocation"));
            lines.push("GO cellular component (experimental)".into());
            let before = lines.len();
            for go in p
                .get("goCellularComponent")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                lines.push(format!(
                    "- {} ({}), {}, {}",
                    str(go, "term").unwrap_or("?"),
                    str(go, "id").unwrap_or("?"),
                    str(go, "code").unwrap_or("?"),
                    str(go, "assignedBy").unwrap_or("?")
                ));
            }
            if lines.len() == before {
                lines.push("- No experimental term in this entry.".into());
            }
            lines.push("Function".into());
            lines.extend(statements(p, "function"));
            lines.push(format!(
                "Source: {}. {notice}",
                str(p, "url").unwrap_or("UniProt")
            ));
            lines.join("\n")
        }
        (Some("ambiguous"), _) => {
            let mut lines = vec![format!(
                "\"{asked}\" does not name one entry. Call again with one accession:"
            )];
            for c in data
                .get("candidates")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                lines.push(format!(
                    "- {}, {}, {}",
                    str(c, "accession").unwrap_or("?"),
                    str(c, "entryName").unwrap_or("?"),
                    str(c, "name").unwrap_or("?")
                ));
            }
            lines.push(notice.into());
            lines.join("\n")
        }
        _ => format!(
            "No UniProtKB/Swiss-Prot entry matches \"{asked}\". Pass an accession, an entry name, \
             or a gene symbol with its organism."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn papers_show_identity_and_a_bounded_abstract() {
        let text = papers(&[
            json!({"primaryId": "arxiv:1", "title": "T", "authors": "A, B",
            "abstract": "x ".repeat(1000), "passage": "p\np", "createdDate": "2020-01-01"}),
        ]);
        assert!(text.starts_with("## [arxiv:1] T\nAuthors: A; B\nDates: created 2020-01-01\n"));
        assert!(text.ends_with("Passage: p p"));
        assert!(text.len() < 800);
        assert_eq!(papers(&[]), "(no results)");
        let many = json!({"authors": (0..20).map(|i| format!("N{i}")).collect::<Vec<_>>()});
        assert!(authors(&many).unwrap().ends_with("+5 more"));
    }

    #[test]
    fn a_paper_shows_its_ids() {
        let text = paper(
            &json!({"title": "T", "paperId": "9", "ids": {"doi": ["10.1/x"]},
            "categories": ["cs.LG"], "abstract": "a  b"}),
        );
        assert!(text.contains("IDs: doi:10.1/x") && text.contains("Categories: cs.LG"));
        assert!(text.ends_with("a b"));
    }

    #[test]
    fn evidence_stays_with_its_statement() {
        let text = protein(
            "PRKCB",
            &json!({"match": "found", "notice": "N", "protein": {"gene": "PRKCB", "accession": "P05771",
                "entryName": "KPCB_HUMAN", "name": "Protein kinase C beta", "url": "https://u",
                "subcellularLocation": [{"text": "Cytoplasm.", "evidence": [{"kind": "experimental", "paperId": "pmid:1"}]}],
                "function": [{"text": "Kinase"}]}}),
        );
        assert!(text.contains("- Cytoplasm. Experimental [pmid:1]"));
        assert!(text.contains("- Kinase. No evidence tag"));
        assert!(protein("X", &json!({"match": "not_found"})).contains("No UniProtKB"));
        let many = protein(
            "X",
            &json!({"match": "ambiguous", "candidates": [{"accession": "P1"}]}),
        );
        assert!(many.contains("- P1"));
    }

    #[test]
    fn ranked_results_show_their_source() {
        assert!(
            developer(&[
                json!({"id": "issue:a/b#1", "title": "T", "url": "https://x",
            "passages": [{"text": "one"}, {"text": "two"}]})
            ])
            .ends_with("https://x\none\n---\ntwo")
        );
        assert!(
            gov(&[json!({"title": "T", "url": "https://g"})]).starts_with("## 1. T\nhttps://g")
        );
        assert_eq!(gov(&[]), "(no results)");
        assert_eq!(developer(&[]), "(no results)");
    }
}
