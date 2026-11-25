//! Wire shapes of the specialized indexes: `/v2/search/research/*`, `/v2/search/developer` and
//! `/v2/search/gov`.

use std::collections::BTreeSet;

use fc_core::index::{
    DevKind, DevPassage, DeveloperPage, DeveloperQuery, GovQuery, GovResult, Organism, Paper,
    PaperQuery, PaperSort, PaperView, ProteinCandidate, ProteinEntry, ProteinEvidence,
    ProteinLookup, ProteinMatch, ProteinOutcome, ProteinStatement, SimilarMode, SimilarPapers,
    SimilarQuery,
};
use fc_core::{FcError, FcResult};
use serde_json::{Map, Value, json};

/// Decoded query-string pairs, in order.
#[derive(Debug, Clone, Default)]
pub struct Params(Vec<(String, String)>);

const MAX_QUERY_CHARS: usize = 2000;
const MAX_LIST: usize = 64;

/// One invalid parameter.
fn issue(name: &str, message: &str) -> Value {
    json!({ "path": [name], "message": message, "code": "invalid_value" })
}

fn invalid(what: &str, issues: Vec<Value>) -> FcError {
    let first = issues
        .first()
        .map(|i| {
            format!(
                ": {} {}",
                i["path"][0].as_str().unwrap_or_default(),
                i["message"].as_str().unwrap_or_default()
            )
        })
        .unwrap_or_default();
    FcError::bad_request(format!("Invalid {what}{first}")).with_details(Value::Array(issues))
}

impl Params {
    #[must_use]
    pub fn new(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }

    /// Repeated values. With `commas`, each may hold a comma-separated list.
    fn many(&self, name: &str, commas: bool) -> Option<Vec<String>> {
        let mut seen = false;
        let mut out = Vec::new();
        // `types[]=a` is how some clients repeat a parameter.
        let bracketed = format!("{name}[]");
        for (n, v) in &self.0 {
            if n == name || *n == bracketed {
                seen = true;
                if commas {
                    out.extend(v.split(',').map(str::trim).map(str::to_string));
                } else {
                    out.push(v.trim().to_string());
                }
            }
        }
        out.retain(|v| !v.is_empty());
        seen.then_some(out)
    }

    /// The parameters as a JSON body, so both forms share one validator.
    fn to_body(&self, lists: &[&str], numbers: &[&str], flags: &[&str], commas: bool) -> Value {
        let mut body = Map::new();
        for (name, value) in &self.0 {
            let name = name.trim_end_matches("[]");
            if body.contains_key(name) {
                continue;
            }
            let value = if lists.contains(&name) {
                json!(self.many(name, commas).unwrap_or_default())
            } else if numbers.contains(&name) {
                value
                    .parse::<i64>()
                    .map_or_else(|_| json!(value), |n| json!(n))
            } else if flags.contains(&name) {
                match value.as_str() {
                    "true" | "1" => json!(true),
                    "false" | "0" => json!(false),
                    other => json!(other),
                }
            } else {
                json!(value)
            };
            body.insert(name.to_string(), value);
        }
        Value::Object(body)
    }
}

/// Reads fields of a JSON body and collects everything wrong with it.
struct Reader<'a> {
    body: &'a Map<String, Value>,
    issues: Vec<Value>,
}

impl<'a> Reader<'a> {
    fn new(body: &'a Value) -> FcResult<Self> {
        let body = body
            .as_object()
            .ok_or_else(|| FcError::bad_request("Bad Request: the body must be a JSON object"))?;
        Ok(Self {
            body,
            issues: Vec::new(),
        })
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        self.body.get(name).filter(|v| !v.is_null())
    }

    fn bad(&mut self, name: &str, message: &str) {
        self.issues.push(issue(name, message));
    }

    fn text(&mut self, name: &str, max: usize) -> Option<String> {
        let v = self.get(name)?;
        match v.as_str().map(str::trim) {
            Some(s) if !s.is_empty() && s.chars().count() <= max => Some(s.to_string()),
            _ => {
                self.bad(name, &format!("must be a string of 1 to {max} characters"));
                None
            }
        }
    }

    fn query(&mut self) -> String {
        if self.get("query").is_none() {
            self.bad("query", "is required");
            return String::new();
        }
        self.text("query", MAX_QUERY_CHARS).unwrap_or_default()
    }

    fn int(&mut self, name: &str, min: u64, max: u64) -> Option<u64> {
        let v = self.get(name)?;
        match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Some(n),
            _ => {
                let message = if max == u64::MAX {
                    format!("must be an integer of at least {min}")
                } else {
                    format!("must be an integer from {min} to {max}")
                };
                self.bad(name, &message);
                None
            }
        }
    }

    fn k(&mut self, max: u64, default: usize) -> usize {
        self.int("k", 1, max)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(default)
    }

    fn flag(&mut self, name: &str) -> Option<bool> {
        let v = self.get(name)?;
        if v.as_bool().is_none() {
            self.bad(name, "must be a boolean");
        }
        v.as_bool()
    }

    /// A list of strings; a single string is a list of one.
    fn list(&mut self, name: &str, max: usize) -> Option<Vec<String>> {
        let items: Vec<&Value> = match self.get(name)? {
            Value::Array(a) => a.iter().collect(),
            one => vec![one],
        };
        let strings: Vec<String> = items
            .iter()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .map(str::to_string)
            .collect();
        if strings.len() != items.len() || items.len() > max {
            self.bad(name, &format!("must be at most {max} non-empty strings"));
            return None;
        }
        Some(strings)
    }

    fn done<T>(self, what: &str, value: T) -> FcResult<T> {
        if self.issues.is_empty() {
            Ok(value)
        } else {
            Err(invalid(what, self.issues))
        }
    }
}

const QUERY_PARAMETERS: &str = "query parameters";
const REQUEST: &str = "request";

fn is_day(s: &str) -> bool {
    let b = s.as_bytes();
    let number = |r: std::ops::Range<usize>| s.get(r).and_then(|x| x.parse::<u32>().ok());
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && number(0..4).is_some()
        && number(5..7).is_some_and(|m| (1..=12).contains(&m))
        && number(8..10).is_some_and(|d| (1..=31).contains(&d))
}

/// `GET /v2/search/research/papers`.
///
/// # Errors
/// 400 naming every invalid parameter.
pub fn parse_paper_search(params: &Params) -> FcResult<PaperQuery> {
    let body = params.to_body(&["authors", "categories"], &["k"], &[], true);
    let mut r = Reader::new(&body)?;
    let date = |r: &mut Reader<'_>, name: &str| {
        let d = r.text(name, 10)?;
        if !is_day(&d) {
            r.bad(name, "must be a date, YYYY-MM-DD");
            return None;
        }
        Some(d)
    };
    let (from, to) = (date(&mut r, "from"), date(&mut r, "to"));
    let sort = match r.text("sort", 32).as_deref() {
        None | Some("relevance") => PaperSort::Relevance,
        Some("date_desc") => PaperSort::DateDesc,
        Some(_) => {
            r.bad("sort", "must be relevance or date_desc");
            PaperSort::Relevance
        }
    };
    let query = PaperQuery {
        query: r.query(),
        k: r.k(500, 40),
        authors: r.list("authors", MAX_LIST).unwrap_or_default(),
        categories: r.list("categories", MAX_LIST).unwrap_or_default(),
        from,
        to,
        sort,
    };
    r.done(QUERY_PARAMETERS, query)
}

/// `GET /v2/search/research/papers/{id}`: the question and passage count of read mode.
///
/// # Errors
/// 400 naming every invalid parameter.
pub fn parse_paper_read(params: &Params) -> FcResult<Option<(String, usize)>> {
    let body = params.to_body(&[], &["k"], &[], false);
    let mut r = Reader::new(&body)?;
    let question = r.text("query", MAX_QUERY_CHARS);
    if r.get("query").is_none() && r.get("k").is_some() {
        r.bad("k", "is only valid together with query");
    }
    let k = r.k(50, 4);
    r.done(QUERY_PARAMETERS, question.map(|q| (q, k)))
}

/// `GET /v2/search/research/papers/{id}/similar`.
///
/// # Errors
/// 400 naming every invalid parameter.
pub fn parse_similar(id: &str, params: &Params) -> FcResult<SimilarQuery> {
    let body = params.to_body(&["anchor"], &["k"], &["rerank"], false);
    let mut r = Reader::new(&body)?;
    if r.get("intent").is_none() {
        r.bad("intent", "is required");
    }
    let mode = match r.text("mode", 32).as_deref() {
        None | Some("similar") => SimilarMode::Similar,
        Some("citers") => SimilarMode::Citers,
        Some("references") => SimilarMode::References,
        Some(_) => {
            r.bad("mode", "must be similar, citers or references");
            SimilarMode::Similar
        }
    };
    let mut seeds = vec![id.to_string()];
    seeds.extend(r.list("anchor", 9).unwrap_or_default());
    let query = SimilarQuery {
        seeds,
        intent: r.text("intent", MAX_QUERY_CHARS).unwrap_or_default(),
        mode,
        k: r.k(500, 40),
        rerank: r.flag("rerank").unwrap_or(false),
    };
    r.done(QUERY_PARAMETERS, query)
}

/// `GET /v2/search/research/proteins`: protein and organism.
///
/// # Errors
/// 400 "Invalid query parameters" with details.
pub fn parse_protein(params: &Params) -> FcResult<(String, String)> {
    let body = params.to_body(&[], &[], &[], false);
    let mut r = Reader::new(&body)?;
    if r.get("protein").is_none() {
        r.bad("protein", "is required");
    }
    let protein = r.text("protein", 200).unwrap_or_default();
    let organism = match r.get("organism") {
        None => "9606".to_string(),
        Some(_) => r.text("organism", 200).unwrap_or_default(),
    };
    if r.issues.is_empty() {
        return Ok((protein, organism));
    }
    // The contract gives this message exactly.
    Err(FcError::bad_request("Invalid query parameters").with_details(Value::Array(r.issues)))
}

/// `GET /v2/search/research/github` (C-011): query and k.
///
/// # Errors
/// 400 naming every invalid parameter.
pub fn parse_github_search(params: &Params) -> FcResult<(String, usize)> {
    let body = params.to_body(&[], &["k"], &[], false);
    let mut r = Reader::new(&body)?;
    let value = (r.query(), r.k(100, 20));
    r.done(QUERY_PARAMETERS, value)
}

const DEV_LISTS: &[&str] = &["types", "repos", "sources", "topic"];

/// `GET /v2/search/developer`.
///
/// # Errors
/// 400 naming every invalid parameter.
pub fn parse_developer_get(params: &Params) -> FcResult<DeveloperQuery> {
    let body = params.to_body(
        DEV_LISTS,
        &["k", "passages", "min_stars", "max_stars"],
        &["archived", "fork"],
        true,
    );
    developer(&body, QUERY_PARAMETERS)
}

/// `POST /v2/search/developer`.
///
/// # Errors
/// 400 naming every invalid field.
pub fn parse_developer_post(body: &Value) -> FcResult<DeveloperQuery> {
    developer(body, REQUEST)
}

fn developer(body: &Value, what: &str) -> FcResult<DeveloperQuery> {
    let mut r = Reader::new(body)?;
    let mut types = Vec::new();
    for t in r.list("types", 16).unwrap_or_default() {
        match DevKind::ALL.iter().find(|k| k.as_str() == t) {
            Some(k) if !types.contains(k) => types.push(*k),
            Some(_) => {}
            None => r.bad("types", "must be doc, issue, pull_request or readme"),
        }
    }
    let skills_only = match r.text("skills", 16).as_deref() {
        None => false,
        Some("only") => true,
        Some(_) => {
            r.bad("skills", "must be only");
            false
        }
    };
    let repos = r.list("repos", 20);
    for slug in repos.iter().flatten() {
        if slug.split('/').filter(|p| !p.is_empty()).count() != 2 || slug.split('/').count() != 2 {
            r.bad("repos", "must be owner/name slugs");
        }
    }
    let query = DeveloperQuery {
        query: r.query(),
        k: r.k(100, 10),
        types,
        repos: repos.filter(|l| !l.is_empty()),
        sources: r.list("sources", 20).filter(|l| !l.is_empty()),
        skills_only,
        passages: r
            .int("passages", 1, 5)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(1),
        language: r.text("language", 100),
        topics: r.list("topic", 8).unwrap_or_default(),
        license: r.text("license", 100),
        min_stars: r.int("min_stars", 0, u64::MAX),
        max_stars: r.int("max_stars", 0, u64::MAX),
        archived: r.flag("archived"),
        fork: r.flag("fork"),
    };
    r.done(what, query)
}

const GOV_FIELDS: &[&str] = &[
    "query",
    "k",
    "jurisdiction",
    "court",
    "courtType",
    "cites",
    "domain",
    "sources",
    // Client identification the pinned SDKs add (C-072).
    "origin",
    "integration",
];

/// Which result groups a gov response has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GovGroups {
    pub web: bool,
    pub gov: bool,
}

/// `GET /v2/search/gov`.
///
/// # Errors
/// 400 naming every invalid or unknown parameter.
pub fn parse_gov_get(
    params: &Params,
    court_types: &[&'static str],
) -> FcResult<(GovQuery, GovGroups)> {
    // `cites` is not comma-split: a printed citation may hold a comma.
    let body = params.to_body(&["cites", "sources"], &["k"], &[], false);
    gov(&body, court_types, QUERY_PARAMETERS)
}

/// `POST /v2/search/gov`.
///
/// # Errors
/// 400 naming every invalid or unknown field.
pub fn parse_gov_post(
    body: &Value,
    court_types: &[&'static str],
) -> FcResult<(GovQuery, GovGroups)> {
    gov(body, court_types, REQUEST)
}

fn gov(body: &Value, court_types: &[&'static str], what: &str) -> FcResult<(GovQuery, GovGroups)> {
    let mut r = Reader::new(body)?;
    let unknown: BTreeSet<&String> = r
        .body
        .keys()
        .filter(|k| !GOV_FIELDS.contains(&k.as_str()))
        .collect();
    if !unknown.is_empty() {
        r.issues.push(json!({
            "code": "unrecognized_keys",
            "keys": unknown,
            "path": [],
            "message": "has unrecognized keys",
        }));
    }
    let jurisdiction = r.text("jurisdiction", 16).map(|j| j.to_lowercase());
    if let Some(j) = &jurisdiction {
        let state = j
            .strip_prefix("us-")
            .is_some_and(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_lowercase()));
        if j != "us" && !state {
            r.bad(
                "jurisdiction",
                "must be us for federal, or us- plus a two-letter state or territory code",
            );
        }
    }
    let court_type = r.text("courtType", 64).and_then(|t| {
        let known = court_types.iter().find(|k| **k == t).copied();
        if known.is_none() {
            r.bad(
                "courtType",
                &format!("must be one of {}", court_types.join(", ")),
            );
        }
        known
    });
    let cites = r.list("cites", 32).unwrap_or_default();
    if r.get("cites").is_some() && cites.is_empty() && r.issues.is_empty() {
        r.bad("cites", "must hold at least one citation");
    }
    let mut groups = GovGroups {
        web: true,
        gov: false,
    };
    if r.get("sources").is_some() {
        let list = r.list("sources", 8).unwrap_or_default();
        groups = GovGroups {
            web: list.iter().any(|s| s == "web"),
            gov: list.iter().any(|s| s == "gov"),
        };
        if list.is_empty() || list.iter().any(|s| s != "web" && s != "gov") {
            r.bad("sources", "must be web, gov or both");
        }
    }
    let domain = r.text("domain", 253).map(|d| d.to_lowercase());
    if let Some(d) = &domain
        && (d.contains(['/', ':', ' ']) || d.starts_with('.') || !d.contains('.'))
    {
        r.bad("domain", "must be a host name such as irs.gov");
    }
    let query = GovQuery {
        query: r.query(),
        k: r.k(100, 10),
        jurisdiction,
        court: r.text("court", 64),
        court_type,
        cites,
        domain,
    };
    r.done(what, (query, groups))
}

fn put(map: &mut Map<String, Value>, key: &str, value: Option<impl Into<Value>>) {
    if let Some(v) = value {
        map.insert(key.into(), v.into());
    }
}

fn paper_result(p: &Paper) -> Value {
    let mut m = Map::new();
    m.insert("paperId".into(), json!(p.paper_id));
    m.insert("primaryId".into(), json!(p.primary_id));
    m.insert("ids".into(), json!(p.ids));
    m.insert("title".into(), json!(p.title));
    m.insert("abstract".into(), json!(p.abstract_text));
    if !p.authors.is_empty() {
        m.insert("authors".into(), json!(p.authors));
    }
    put(&mut m, "createdDate", p.created.clone());
    put(&mut m, "updateDate", p.updated.clone());
    m.insert("score".into(), json!(p.score));
    if let Some(s) = &p.signals {
        m.insert(
            "signals".into(),
            json!({
                "structural": s.structural,
                "semantic": s.semantic,
                "articleRank": s.article_rank,
                "seedOverlap": s.seed_overlap,
            }),
        );
    }
    Value::Object(m)
}

/// `ResearchSearchPapersResponse`.
#[must_use]
pub fn papers_to_wire(papers: &[Paper]) -> Value {
    json!({
        "success": true,
        "results": papers.iter().map(paper_result).collect::<Vec<_>>(),
    })
}

/// `ResearchPaperMetadataResponse`, or `ResearchReadPaperResponse` with a question.
#[must_use]
pub fn paper_to_wire(view: &PaperView, question: Option<&str>) -> Value {
    let p = &view.paper;
    let mut m = Map::new();
    m.insert("paperId".into(), json!(p.paper_id));
    m.insert("ids".into(), json!(p.ids));
    m.insert("title".into(), json!(p.title));
    m.insert("abstract".into(), json!(p.abstract_text));
    if !p.authors.is_empty() {
        m.insert("authors".into(), json!(p.authors.join(", ")));
    }
    if !p.categories.is_empty() {
        m.insert("categories".into(), json!(p.categories));
    }
    put(&mut m, "createdDate", p.created.clone());
    put(&mut m, "updateDate", p.updated.clone());
    let mut body = json!({ "success": true, "paper": m });
    if let (Some(q), Some(passages)) = (question, &view.passages) {
        body["paperId"] = json!(p.paper_id);
        body["query"] = json!(q);
        body["passages"] = passages
            .iter()
            .map(|p| json!({ "text": p.text, "score": p.score }))
            .collect();
    }
    body
}

/// `ResearchSimilarPapersResponse`.
#[must_use]
pub fn similar_to_wire(s: &SimilarPapers) -> Value {
    json!({
        "success": true,
        "results": s.results.iter().map(paper_result).collect::<Vec<_>>(),
        "poolSize": s.pool_size,
        "truncated": s.truncated,
        "note": s.note,
    })
}

fn organism(o: &Organism) -> Value {
    let mut m = Map::new();
    m.insert("taxonId".into(), json!(o.taxon_id));
    m.insert("scientificName".into(), json!(o.scientific_name));
    put(&mut m, "commonName", o.common_name.clone());
    Value::Object(m)
}

fn matched_by(m: ProteinMatch) -> &'static str {
    match m {
        ProteinMatch::Accession => "accession",
        ProteinMatch::SecondaryAccession => "secondary_accession",
        ProteinMatch::EntryName => "entry_name",
        ProteinMatch::Gene => "gene",
        ProteinMatch::Synonym => "synonym",
        ProteinMatch::Name => "name",
    }
}

fn candidate(c: &ProteinCandidate) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("accession".into(), json!(c.accession));
    m.insert("entryName".into(), json!(c.entry_name));
    put(&mut m, "gene", c.gene.clone());
    m.insert("name".into(), json!(c.name));
    m.insert("organism".into(), organism(&c.organism));
    m.insert("matchedBy".into(), json!(matched_by(c.matched_by)));
    m
}

fn evidence(list: &[ProteinEvidence]) -> Value {
    list.iter()
        .map(|e| {
            let mut m = Map::new();
            m.insert("kind".into(), json!(e.kind));
            put(&mut m, "eco", e.eco.clone());
            put(&mut m, "paperId", e.paper_id.clone());
            put(&mut m, "fromProtein", e.from_protein.clone());
            Value::Object(m)
        })
        .collect()
}

fn statements(list: &[ProteinStatement]) -> Value {
    list.iter()
        .map(|s| {
            let mut m = Map::new();
            m.insert("text".into(), json!(s.text));
            m.insert("note".into(), json!(s.note));
            put(&mut m, "molecule", s.molecule.clone());
            put(&mut m, "topology", s.topology.clone());
            put(&mut m, "orientation", s.orientation.clone());
            put(&mut m, "diseaseName", s.disease_name.clone());
            put(&mut m, "diseaseAcronym", s.disease_acronym.clone());
            put(&mut m, "mimId", s.mim_id.clone());
            m.insert("evidence".into(), evidence(&s.evidence));
            Value::Object(m)
        })
        .collect()
}

fn entry(e: &ProteinEntry) -> Value {
    let mut m = candidate(&e.head);
    m.insert("synonyms".into(), json!(e.synonyms));
    m.insert("url".into(), json!(e.url));
    m.insert(
        "subcellularLocation".into(),
        statements(&e.subcellular_location),
    );
    m.insert("function".into(), statements(&e.function));
    let go: Vec<Value> = e
        .go_cellular_component
        .iter()
        .map(|g| {
            json!({"id": g.id, "term": g.term, "code": g.code, "assignedBy": g.assigned_by,
                   "paperIds": g.paper_ids})
        })
        .collect();
    m.insert("goCellularComponent".into(), Value::Array(go));
    put(&mut m, "length", e.length);
    put(&mut m, "mass", e.mass);
    m.insert("disease".into(), statements(&e.disease));
    m.insert("ptm".into(), statements(&e.ptm));
    m.insert("subunit".into(), statements(&e.subunit));
    m.insert(
        "tissueSpecificity".into(),
        statements(&e.tissue_specificity),
    );
    m.insert("domain".into(), statements(&e.domain));
    let interactions: Vec<Value> = e
        .interactions
        .iter()
        .map(|i| {
            let mut x = Map::new();
            x.insert("partner".into(), json!(i.partner));
            put(&mut x, "partnerMolecule", i.partner_molecule.clone());
            put(&mut x, "partnerGene", i.partner_gene.clone());
            put(&mut x, "molecule", i.molecule.clone());
            x.insert("organismDiffers".into(), json!(i.organism_differs));
            x.insert("experiments".into(), json!(i.experiments));
            x.insert("intactIds".into(), json!(i.intact_ids));
            Value::Object(x)
        })
        .collect();
    m.insert("interactions".into(), Value::Array(interactions));
    m.insert("interactionCount".into(), json!(e.interaction_count));
    let features: Vec<Value> = e
        .features
        .iter()
        .map(|f| {
            let mut x = Map::new();
            x.insert("type".into(), json!(f.kind));
            put(&mut x, "start", f.start);
            put(&mut x, "end", f.end);
            put(&mut x, "molecule", f.molecule.clone());
            put(&mut x, "description", f.description.clone());
            put(&mut x, "id", f.id.clone());
            put(&mut x, "ligand", f.ligand.clone());
            put(&mut x, "ligandId", f.ligand_id.clone());
            x.insert("evidence".into(), evidence(&f.evidence));
            Value::Object(x)
        })
        .collect();
    m.insert("features".into(), Value::Array(features));
    m.insert("featureCount".into(), json!(e.feature_count));
    m.insert("variantCount".into(), json!(e.variant_count));
    m.insert("pdbCrossReferenceCount".into(), json!(e.pdb_count));
    m.insert("paperIds".into(), json!(e.paper_ids));
    Value::Object(m)
}

/// The three protein lookup shapes.
#[must_use]
pub fn protein_to_wire(l: &ProteinLookup) -> Value {
    let notice = format!(
        "Protein data from UniProtKB/Swiss-Prot release {}. Copyright UniProt Consortium, \
         https://www.uniprot.org. CC BY 4.0, https://creativecommons.org/licenses/by/4.0/. No \
         warranty, see https://www.uniprot.org/help/license. Selected fields, reformatted.",
        l.release
    );
    let mut m = Map::new();
    m.insert("success".into(), json!(true));
    m.insert("release".into(), json!(l.release));
    match &l.outcome {
        ProteinOutcome::Found(e) => {
            m.insert("match".into(), json!("found"));
            m.insert("protein".into(), entry(e));
        }
        ProteinOutcome::Ambiguous { candidates, count } => {
            m.insert("match".into(), json!("ambiguous"));
            let list: Vec<Value> = candidates
                .iter()
                .map(|c| Value::Object(candidate(c)))
                .collect();
            m.insert("candidates".into(), Value::Array(list));
            m.insert("candidateCount".into(), json!(count));
        }
        ProteinOutcome::NotFound => {
            m.insert("match".into(), json!("not_found"));
        }
    }
    m.insert("notice".into(), json!(notice));
    Value::Object(m)
}

fn passage(p: &DevPassage) -> Value {
    let mut m = Map::new();
    m.insert("text".into(), json!(p.text));
    put(&mut m, "citation_url", p.citation_url.clone());
    if let Some(full) = p.full_len {
        m.insert("truncated".into(), json!(true));
        m.insert(
            "served_span".into(),
            json!({"start": 0, "end": p.text.len()}),
        );
        m.insert("full_tokens_est".into(), json!(full.div_ceil(4)));
    }
    Value::Object(m)
}

/// `DeveloperSearchResponse`.
#[must_use]
pub fn developer_to_wire(page: &DeveloperPage) -> Value {
    let results: Vec<Value> = page
        .results
        .iter()
        .map(|r| {
            let mut m = Map::new();
            m.insert("id".into(), json!(r.id));
            m.insert("url".into(), json!(r.url));
            put(&mut m, "title", r.title.clone());
            m.insert("passages".into(), r.passages.iter().map(passage).collect());
            put(&mut m, "license", r.license.clone());
            Value::Object(m)
        })
        .collect();
    let mut body = json!({"success": true, "partial": page.partial, "results": results});
    if let Some(repos) = &page.repos {
        body["repos"] = repos
            .iter()
            .map(|r| {
                let mut m = Map::new();
                m.insert("repo".into(), json!(r.repo));
                put(&mut m, "canonicalRepo", r.canonical.clone());
                m.insert("indexed".into(), json!(r.indexed));
                m.insert(
                    "types".into(),
                    json!({"issue": r.issue, "pullRequest": r.pull_request, "readme": r.readme}),
                );
                Value::Object(m)
            })
            .collect();
    }
    if let Some(sources) = &page.sources {
        body["sources"] = sources
            .iter()
            .map(|(id, indexed)| json!({"source": id, "indexed": indexed}))
            .collect();
    }
    body
}

fn gov_result(r: &GovResult, position: usize, labels: bool) -> Value {
    let mut m = Map::new();
    m.insert("url".into(), json!(r.url));
    m.insert("title".into(), json!(r.title));
    m.insert("description".into(), json!(r.description));
    m.insert("position".into(), json!(position));
    if labels {
        put(&mut m, "jurisdiction", r.jurisdiction.clone());
        put(&mut m, "court", r.court.clone());
        put(&mut m, "courtType", r.court_type);
        if !r.cites.is_empty() {
            m.insert("cites".into(), json!(r.cites));
        }
        if !r.cited_as.is_empty() {
            m.insert("citedAs".into(), json!(r.cited_as));
        }
        put(&mut m, "lang", r.lang.clone());
        put(&mut m, "updatedAt", r.updated_at);
    }
    Value::Object(m)
}

/// `GovSearchResponse`.
#[must_use]
pub fn gov_to_wire(results: &[GovResult], groups: GovGroups) -> Value {
    let list = |labels: bool| -> Value {
        results
            .iter()
            .enumerate()
            .map(|(i, r)| gov_result(r, i + 1, labels))
            .collect()
    };
    let mut data = Map::new();
    if groups.web {
        data.insert("web".into(), list(false));
    }
    if groups.gov {
        data.insert("gov".into(), list(true));
    }
    json!({"success": true, "data": data})
}

/// `GET /v2/search/research/github` (C-011): the deprecated shape the pinned SDKs declare.
#[must_use]
pub fn github_search_to_wire(page: &DeveloperPage) -> Value {
    let results: Vec<Value> = page
        .results
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let (kind, rest) = r.id.split_once(':')?;
            let mut m = Map::new();
            let (result_type, page_type) = match kind {
                "issue" => ("github_history", Some("issue")),
                "pull_request" => ("github_history", Some("pull")),
                "readme" => ("repo_readme", None),
                _ => return None,
            };
            let (repo, number) = match rest.split_once('#') {
                Some((repo, n)) => (repo, n.parse::<u64>().ok()),
                None => (rest, None),
            };
            m.insert("resultType".into(), json!(result_type));
            m.insert("repo".into(), json!(repo));
            m.insert("url".into(), json!(r.url));
            put(&mut m, "pageType", page_type);
            put(&mut m, "number", number);
            m.insert("segmentCount".into(), json!(r.passages.len()));
            if result_type == "repo_readme" {
                m.insert("readmeUrl".into(), json!(format!("{}#readme", r.url)));
            }
            let text = r
                .passages
                .first()
                .map(|p| p.text.clone())
                .unwrap_or_default();
            m.insert(
                "snippet".into(),
                json!(text.chars().take(300).collect::<String>()),
            );
            m.insert("contentMd".into(), json!(text));
            m.insert(
                "scores".into(),
                json!({"rrf": 1.0 / (60.0 + i as f64 + 1.0)}),
            );
            Some(Value::Object(m))
        })
        .collect();
    json!({
        "success": true,
        "results": results,
        "warnings": ["GET /v2/search/research/github is deprecated. Use /v2/search/developer."],
        "replacement": "/v2/search/developer",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::ErrorCode;

    fn params(q: &str) -> Params {
        Params::new(
            q.split('&')
                .filter(|s| !s.is_empty())
                .map(|p| {
                    let (k, v) = p.split_once('=').unwrap();
                    (k.to_string(), v.to_string())
                })
                .collect(),
        )
    }

    #[test]
    fn paper_search_reads_repeated_and_comma_lists() {
        let q = parse_paper_search(&params(
            "query=x&k=5&authors=A,B&authors=C&categories=cs.LG&from=2021-01-01&sort=date_desc&origin=o",
        ))
        .unwrap();
        assert_eq!(q.authors, ["A", "B", "C"]);
        assert_eq!((q.k, q.sort), (5, PaperSort::DateDesc));
        assert_eq!(parse_paper_search(&params("query=x")).unwrap().k, 40);
    }

    #[test]
    fn bad_values_are_named() {
        for (q, field) in [
            ("", "query"),
            ("query=", "query"),
            ("query=x&k=0", "k"),
            ("query=x&k=501", "k"),
            ("query=x&k=abc", "k"),
            ("query=x&from=2021-13-01", "from"),
            ("query=x&to=yesterday", "to"),
            ("query=x&sort=newest", "sort"),
        ] {
            let e = parse_paper_search(&params(q)).unwrap_err();
            assert_eq!(e.code, ErrorCode::BadRequest, "{q}");
            assert_eq!(e.details.unwrap()[0]["path"][0], field, "{q}");
        }
        assert!(parse_paper_read(&params("k=3")).is_err());
        assert_eq!(
            parse_paper_read(&params("query=q&k=3")).unwrap(),
            Some(("q".into(), 3))
        );
        assert!(parse_similar("1", &params("mode=similar")).is_err());
        assert!(parse_similar("1", &params("intent=x&mode=no")).is_err());
        let s = parse_similar("1", &params("intent=x&anchor=2&anchor=3&rerank=true")).unwrap();
        assert_eq!(s.seeds, ["1", "2", "3"]);
        assert!(s.rerank);
    }

    #[test]
    fn protein_errors_use_the_contract_message() {
        for q in [
            "",
            "protein=",
            "protein=%20".trim_end_matches("%20"),
            "protein=x&organism=",
        ] {
            let e = parse_protein(&params(q)).unwrap_err();
            assert_eq!(e.message, "Invalid query parameters", "{q}");
            assert!(e.details.unwrap().is_array());
        }
        let long = format!("protein={}", "x".repeat(201));
        assert!(parse_protein(&params(&long)).is_err());
        assert_eq!(
            parse_protein(&params("protein=%20RPUSD3".replace("%20", " ").as_str())).unwrap(),
            ("RPUSD3".into(), "9606".into())
        );
    }

    #[test]
    fn both_developer_forms_agree() {
        let get = parse_developer_get(&params(
            "query=x&types=issue,readme&repos=a/b&repos=c/d&min_stars=5&archived=false&topic=async",
        ))
        .unwrap();
        let post = parse_developer_post(&json!({
            "query": "x", "types": ["issue", "readme"], "repos": ["a/b", "c/d"],
            "min_stars": 5, "archived": false, "topic": "async", "origin": "sdk"
        }))
        .unwrap();
        assert_eq!(get, post);
        for bad in [
            json!({"query": "x", "types": ["nope"]}),
            json!({"query": "x", "passages": 6}),
            json!({"query": "x", "skills": "all"}),
            json!({"query": "x", "repos": ["nope"]}),
            json!({"query": "x", "archived": "yes"}),
            json!({"query": "x", "sources": vec!["s"; 21]}),
            json!({"query": 5}),
            json!([]),
        ] {
            assert!(parse_developer_post(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn gov_refuses_unknown_fields_but_not_client_identification() {
        let types = &["federal-supreme"];
        let (q, g) = parse_gov_post(
            &json!({"query": "x", "origin": "js-sdk", "cites": "5 U.S. 137", "sources": ["gov"],
                    "courtType": "federal-supreme", "jurisdiction": "US"}),
            types,
        )
        .unwrap();
        assert_eq!(q.cites, ["5 U.S. 137"]);
        assert_eq!(q.jurisdiction.as_deref(), Some("us"));
        assert_eq!(
            g,
            GovGroups {
                web: false,
                gov: true
            }
        );
        let e = parse_gov_post(&json!({"query": "x", "nope": 1}), types).unwrap_err();
        let d = e.details.unwrap();
        assert_eq!(d[0]["code"], "unrecognized_keys");
        assert_eq!(d[0]["keys"][0], "nope");
        for bad in [
            json!({"query": "x", "jurisdiction": "us-cal"}),
            json!({"query": "x", "courtType": "no"}),
            json!({"query": "x", "sources": []}),
            json!({"query": "x", "sources": "news"}),
            json!({"query": "x", "cites": []}),
            json!({"query": "x", "cites": vec!["5 U.S. 137"; 33]}),
            json!({"query": "x", "domain": "https://irs.gov/"}),
        ] {
            assert!(parse_gov_post(&bad, types).is_err(), "{bad}");
        }
        let (q, g) = parse_gov_get(
            &params("query=x&cites=90 Fed. Reg. 12,345&cites=5 U.S. 137&sources=web&sources=gov"),
            types,
        )
        .unwrap();
        assert_eq!(q.cites, ["90 Fed. Reg. 12,345", "5 U.S. 137"]);
        assert!(g.web && g.gov);
    }

    #[test]
    fn truncated_passages_carry_their_span() {
        let p = passage(&DevPassage {
            text: "abcd".into(),
            citation_url: None,
            full_len: Some(10),
        });
        assert_eq!(
            p,
            json!({"text": "abcd", "truncated": true, "served_span": {"start": 0, "end": 4},
                   "full_tokens_est": 3})
        );
    }
}
