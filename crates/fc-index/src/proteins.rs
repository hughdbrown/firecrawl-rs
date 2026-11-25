//! Protein lookup over the UniProt REST API (reviewed Swiss-Prot entries only).

use std::collections::BTreeSet;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::index::{
    GoTerm, Organism, ProteinCandidate, ProteinEntry, ProteinEvidence, ProteinFeature,
    ProteinInteraction, ProteinLookup, ProteinMatch, ProteinOutcome, ProteinStatement,
};
use fc_core::{ErrorCode, FcError, FcResult, PrincipalId};
use fc_net::{PoliteClient, UpstreamError};
use serde_json::Value;

use crate::upstream::{client, list, text};

const MAX_CANDIDATES: usize = 10;
const MAX_INTERACTIONS: usize = 25;
const MAX_FEATURES: usize = 50;
const HUMAN: u64 = 9606;

/// GO evidence codes that count as experimental here.
const GO_CODES: &[&str] = &["IDA", "HDA", "IPI", "IMP", "IEP", "EXP", "HTP", "IGI"];

#[derive(Debug)]
pub struct Proteins {
    uniprot: Option<PoliteClient>,
}

/// What kind of identifier the caller gave.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Accession(String),
    EntryName(String),
    Symbol,
}

impl Proteins {
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            uniprot: client(
                config,
                &config.indexes.base_urls.uniprot,
                Duration::from_millis(200),
                4,
            ),
        }
    }

    pub(crate) async fn lookup(
        &self,
        p: &PrincipalId,
        protein: &str,
        organism: &str,
    ) -> FcResult<ProteinLookup> {
        let Some(api) = &self.uniprot else {
            return Err(FcError::unavailable(
                "The protein index",
                "indexes.base_urls.uniprot is empty",
            ));
        };
        let mut release = String::new();
        let outcome = match kind(protein) {
            Kind::Accession(acc) => {
                let q = format!("(accession:{acc}) OR (sec_acc:{acc})");
                let entries = search(api, p, &q, 50, &mut release).await?;
                let primary = entries
                    .iter()
                    .find(|e| text(e, "primaryAccession").as_deref() == Some(acc.as_str()));
                match primary {
                    Some(e) => found(e, ProteinMatch::Accession),
                    None => several(&entries, None, |e| {
                        list(e, "secondaryAccessions")
                            .iter()
                            .any(|a| a.as_str() == Some(acc.as_str()))
                            .then_some(ProteinMatch::SecondaryAccession)
                    }),
                }
            }
            Kind::EntryName(name) => {
                let entries = search(api, p, &format!("id:{name}"), 5, &mut release).await?;
                several(&entries, None, |e| {
                    (text(e, "uniProtkbId").as_deref() == Some(name.as_str()))
                        .then_some(ProteinMatch::EntryName)
                })
            }
            Kind::Symbol => {
                let taxon = self.taxon(api, p, organism).await?;
                self.symbol(api, p, protein.trim(), taxon, &mut release)
                    .await?
            }
        };
        Ok(ProteinLookup { release, outcome })
    }

    /// A gene symbol, gene synonym or exact protein name.
    async fn symbol(
        &self,
        api: &PoliteClient,
        p: &PrincipalId,
        wanted: &str,
        taxon: u64,
        release: &mut String,
    ) -> FcResult<ProteinOutcome> {
        // Quotes and backslashes would end the phrase; the rest is literal inside it.
        let phrase: String = wanted
            .chars()
            .map(|c| if matches!(c, '"' | '\\') { ' ' } else { c })
            .collect();
        let phrase = phrase.trim();
        if phrase.is_empty() {
            return Ok(ProteinOutcome::NotFound);
        }
        for field in ["gene_exact", "protein_name"] {
            let matcher = |e: &Value| symbol_match(e, wanted);
            let scoped = format!("({field}:\"{phrase}\") AND (organism_id:{taxon})");
            let entries = search(api, p, &scoped, 100, release).await?;
            let outcome = several(&entries, Some(taxon), matcher);
            if outcome != ProteinOutcome::NotFound {
                return Ok(outcome);
            }
        }
        // In another organism it is never `found`: the caller asked for this one.
        for field in ["gene_exact", "protein_name"] {
            let q = format!("{field}:\"{phrase}\"");
            let entries = search(api, p, &q, 100, release).await?;
            let candidates = candidates(&entries, Some(taxon), |e| symbol_match(e, wanted));
            if !candidates.is_empty() {
                return Ok(ambiguous(candidates));
            }
        }
        Ok(ProteinOutcome::NotFound)
    }

    async fn taxon(&self, api: &PoliteClient, p: &PrincipalId, organism: &str) -> FcResult<u64> {
        let organism = organism.trim();
        let unknown = || {
            FcError::bad_request(format!(
                "unknown organism '{organism}': pass an NCBI taxon ID such as 9606, a scientific \
                 name such as Homo sapiens, or a UniProt common name such as Human"
            ))
        };
        if let Ok(id) = organism.parse::<u64>() {
            if id == HUMAN {
                return Ok(id);
            }
            let id_text = id.to_string();
            let url = api.url(&["taxonomy", &id_text]).map_err(failed)?;
            return match api.get(p, url).await {
                Ok(_) => Ok(id),
                Err(UpstreamError::NotFound | UpstreamError::Status(400)) => Err(unknown()),
                Err(e) => Err(failed(e)),
            };
        }
        if ["homo sapiens", "human"].contains(&organism.to_lowercase().as_str()) {
            return Ok(HUMAN);
        }
        let phrase = organism.replace(['"', '\\'], " ");
        let mut url = api.url(&["taxonomy", "search"]).map_err(failed)?;
        url.query_pairs_mut()
            .append_pair(
                "query",
                &format!("(scientific:\"{phrase}\") OR (common:\"{phrase}\")"),
            )
            .append_pair("format", "json")
            .append_pair("size", "100");
        let body = match api.get(p, url).await {
            Ok(r) => r.json().map_err(failed)?,
            Err(UpstreamError::Status(400)) => return Err(unknown()),
            Err(e) => return Err(failed(e)),
        };
        let same = |v: Option<String>| v.is_some_and(|s| s.eq_ignore_ascii_case(organism));
        let ids: BTreeSet<u64> = list(&body, "results")
            .iter()
            .filter(|t| same(text(t, "scientificName")) || same(text(t, "commonName")))
            .filter_map(|t| t.get("taxonId")?.as_u64())
            .collect();
        match ids.len() {
            0 => Err(unknown()),
            1 => ids.first().copied().ok_or_else(unknown),
            _ => {
                let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
                Err(FcError::bad_request(format!(
                    "organism '{organism}' names more than one taxon: pass one of the NCBI taxon \
                     IDs {}",
                    ids.join(", ")
                )))
            }
        }
    }
}

fn failed(e: UpstreamError) -> FcError {
    let code = match e {
        UpstreamError::Timeout => ErrorCode::GatewayTimeout,
        _ => ErrorCode::BadGateway,
    };
    FcError::new(code, format!("UniProt {e}"))
}

/// Reviewed entries for a query. UniProt answers 400 to a query it can't parse, which here can
/// only mean that the caller's text matches nothing.
async fn search(
    api: &PoliteClient,
    p: &PrincipalId,
    query: &str,
    size: usize,
    release: &mut String,
) -> FcResult<Vec<Value>> {
    let mut url = api.url(&["uniprotkb", "search"]).map_err(failed)?;
    url.query_pairs_mut()
        .append_pair("query", &format!("({query}) AND (reviewed:true)"))
        .append_pair("format", "json")
        .append_pair("size", &size.to_string());
    let body = match api.get(p, url).await {
        Ok(r) => r,
        Err(UpstreamError::Status(400)) => return Ok(Vec::new()),
        Err(e) => return Err(failed(e)),
    };
    if let Some(r) = body
        .headers
        .get("x-uniprot-release")
        .and_then(|v| v.to_str().ok())
    {
        *release = r.to_string();
    }
    let body = body.json().map_err(failed)?;
    Ok(list(&body, "results").to_vec())
}

fn kind(raw: &str) -> Kind {
    let s = raw.trim().to_ascii_uppercase();
    let base = match s.split_once('-') {
        Some((b, iso)) if !iso.is_empty() && iso.bytes().all(|c| c.is_ascii_digit()) => b,
        _ => s.as_str(),
    };
    if is_accession(base) {
        return Kind::Accession(base.to_string());
    }
    if let Some((a, b)) = s.split_once('_')
        && (1..=11).contains(&a.len())
        && (1..=5).contains(&b.len())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && !b.contains('_')
    {
        return Kind::EntryName(s);
    }
    Kind::Symbol
}

/// UniProt's accession pattern.
fn is_accession(s: &str) -> bool {
    let b = s.as_bytes();
    let d = |i: usize| b[i].is_ascii_digit();
    let u = |i: usize| b[i].is_ascii_uppercase();
    let an = |i: usize| d(i) || u(i);
    let block = |i: usize| u(i) && an(i + 1) && an(i + 2) && d(i + 3);
    match b.len() {
        6 if matches!(b[0], b'O' | b'P' | b'Q') => d(1) && an(2) && an(3) && an(4) && d(5),
        6 => u(0) && d(1) && block(2),
        10 => u(0) && !matches!(b[0], b'O' | b'P' | b'Q') && d(1) && block(2) && block(6),
        _ => false,
    }
}

fn full_names(entry: &Value) -> Vec<String> {
    let Some(d) = entry.get("proteinDescription") else {
        return Vec::new();
    };
    d.get("recommendedName")
        .into_iter()
        .chain(list(d, "alternativeNames"))
        .chain(list(d, "submissionNames"))
        .filter_map(|n| text(n.get("fullName")?, "value"))
        .collect()
}

fn gene_of(entry: &Value) -> Option<String> {
    list(entry, "genes")
        .iter()
        .find_map(|g| text(g.get("geneName")?, "value"))
}

fn synonyms_of(entry: &Value) -> Vec<String> {
    list(entry, "genes")
        .iter()
        .flat_map(|g| list(g, "synonyms"))
        .filter_map(|s| text(s, "value"))
        .collect()
}

fn symbol_match(entry: &Value, wanted: &str) -> Option<ProteinMatch> {
    let same = |s: &String| s.eq_ignore_ascii_case(wanted);
    let genes: Vec<String> = list(entry, "genes")
        .iter()
        .filter_map(|g| text(g.get("geneName")?, "value"))
        .collect();
    if genes.iter().any(same) {
        Some(ProteinMatch::Gene)
    } else if synonyms_of(entry).iter().any(same) {
        Some(ProteinMatch::Synonym)
    } else if full_names(entry).iter().any(same) {
        Some(ProteinMatch::Name)
    } else {
        None
    }
}

fn organism_of(entry: &Value) -> Organism {
    let o = entry.get("organism").cloned().unwrap_or_default();
    Organism {
        taxon_id: o.get("taxonId").and_then(Value::as_u64).unwrap_or(0),
        scientific_name: text(&o, "scientificName").unwrap_or_default(),
        common_name: text(&o, "commonName"),
    }
}

fn candidate(entry: &Value, matched_by: ProteinMatch) -> Option<ProteinCandidate> {
    Some(ProteinCandidate {
        accession: text(entry, "primaryAccession")?,
        entry_name: text(entry, "uniProtkbId")?,
        gene: gene_of(entry),
        name: full_names(entry).into_iter().next().unwrap_or_default(),
        organism: organism_of(entry),
        matched_by,
    })
}

fn candidates(
    entries: &[Value],
    taxon: Option<u64>,
    matcher: impl Fn(&Value) -> Option<ProteinMatch>,
) -> Vec<ProteinCandidate> {
    let mut out: Vec<ProteinCandidate> = entries
        .iter()
        .filter_map(|e| candidate(e, matcher(e)?))
        .collect();
    out.sort_by_key(|c| (taxon != Some(c.organism.taxon_id), c.accession.clone()));
    out
}

fn ambiguous(mut candidates: Vec<ProteinCandidate>) -> ProteinOutcome {
    let count = candidates.len();
    candidates.truncate(MAX_CANDIDATES);
    ProteinOutcome::Ambiguous { candidates, count }
}

/// One best match is `found`; several equally good ones are `ambiguous`.
fn several(
    entries: &[Value],
    taxon: Option<u64>,
    matcher: impl Fn(&Value) -> Option<ProteinMatch>,
) -> ProteinOutcome {
    let all = candidates(entries, taxon, matcher);
    let Some(best) = all.iter().map(|c| c.matched_by).min() else {
        return ProteinOutcome::NotFound;
    };
    let top: Vec<ProteinCandidate> = all.into_iter().filter(|c| c.matched_by == best).collect();
    if let [only] = top.as_slice() {
        let entry = entries
            .iter()
            .find(|e| text(e, "primaryAccession").as_ref() == Some(&only.accession));
        return entry.map_or(ProteinOutcome::NotFound, |e| found(e, best));
    }
    ambiguous(top)
}

fn found(entry: &Value, matched_by: ProteinMatch) -> ProteinOutcome {
    parse_entry(entry, matched_by).map_or(ProteinOutcome::NotFound, |e| {
        ProteinOutcome::Found(Box::new(e))
    })
}

/// The evidence kind of an ECO code, as the contract names them.
fn evidence_kind(eco: &str) -> &'static str {
    match eco {
        "ECO:0000269" | "ECO:0000314" | "ECO:0000315" | "ECO:0000353" => "experimental",
        "ECO:0007744" | "ECO:0007829" | "ECO:0007005" => "large_scale_experimental",
        "ECO:0000303" => "author_statement",
        "ECO:0000305" => "curator_inference",
        "ECO:0000250" => "by_similarity",
        "ECO:0000255" | "ECO:0000256" | "ECO:0000259" => "sequence_analysis",
        _ => "imported",
    }
}

fn evidence(v: &Value) -> Vec<ProteinEvidence> {
    let out: Vec<ProteinEvidence> = list(v, "evidences")
        .iter()
        .filter_map(|e| {
            let eco = text(e, "evidenceCode")?;
            let (source, id) = (text(e, "source"), text(e, "id"));
            let kind = evidence_kind(&eco);
            Some(ProteinEvidence {
                kind,
                eco: Some(eco),
                paper_id: id
                    .clone()
                    .filter(|_| source.as_deref() == Some("PubMed"))
                    .map(|id| format!("pmid:{id}")),
                from_protein: id.filter(|_| {
                    kind == "by_similarity"
                        && source
                            .as_deref()
                            .is_some_and(|s| s.starts_with("UniProtKB"))
                }),
            })
        })
        .collect();
    if out.is_empty() {
        return vec![ProteinEvidence {
            kind: "untagged",
            eco: None,
            paper_id: None,
            from_protein: None,
        }];
    }
    out
}

/// Text statements of one comment type.
fn statements(entry: &Value, comment: &str) -> Vec<ProteinStatement> {
    let mut out = Vec::new();
    for c in of_type(entry, comment) {
        for t in list(c, "texts") {
            if let Some(value) = text(t, "value") {
                out.push(ProteinStatement {
                    text: value,
                    molecule: text(c, "molecule"),
                    evidence: evidence(t),
                    ..ProteinStatement::default()
                });
            }
        }
    }
    out
}

fn of_type<'a>(entry: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    list(entry, "comments")
        .iter()
        .filter(move |c| c.get("commentType").and_then(Value::as_str) == Some(kind))
}

fn notes(comment: &Value, base: &ProteinStatement) -> Vec<ProteinStatement> {
    comment
        .get("note")
        .map_or(&[][..], |n| list(n, "texts"))
        .iter()
        .filter_map(|t| {
            Some(ProteinStatement {
                text: text(t, "value")?,
                evidence: evidence(t),
                ..base.clone()
            })
        })
        .collect()
}

fn locations(entry: &Value) -> Vec<ProteinStatement> {
    let mut out = Vec::new();
    for c in of_type(entry, "SUBCELLULAR LOCATION") {
        let molecule = text(c, "molecule");
        for l in list(c, "subcellularLocations") {
            let part = |key: &str| l.get(key).and_then(|v| text(v, "value"));
            let Some(value) = part("location") else {
                continue;
            };
            out.push(ProteinStatement {
                text: value,
                molecule: molecule.clone(),
                topology: part("topology"),
                orientation: part("orientation"),
                evidence: l.get("location").map(evidence).unwrap_or_default(),
                ..ProteinStatement::default()
            });
        }
        out.extend(notes(
            c,
            &ProteinStatement {
                note: true,
                molecule,
                ..ProteinStatement::default()
            },
        ));
    }
    out
}

fn diseases(entry: &Value) -> Vec<ProteinStatement> {
    let mut out = Vec::new();
    for c in of_type(entry, "DISEASE") {
        let d = c.get("disease").cloned().unwrap_or_default();
        let base = ProteinStatement {
            molecule: text(c, "molecule"),
            disease_name: text(&d, "diseaseId"),
            disease_acronym: text(&d, "acronym"),
            mim_id: d
                .get("diseaseCrossReference")
                .filter(|x| text(x, "database").as_deref() == Some("MIM"))
                .and_then(|x| text(x, "id")),
            ..ProteinStatement::default()
        };
        if let Some(value) = text(&d, "description") {
            out.push(ProteinStatement {
                text: value,
                evidence: evidence(&d),
                ..base.clone()
            });
        }
        out.extend(notes(c, &base));
    }
    out
}

fn go_terms(entry: &Value) -> Vec<GoTerm> {
    list(entry, "uniProtKBCrossReferences")
        .iter()
        .filter(|x| text(x, "database").as_deref() == Some("GO"))
        .filter_map(|x| {
            let prop = |key: &str| {
                list(x, "properties")
                    .iter()
                    .find(|p| text(p, "key").as_deref() == Some(key))
                    .and_then(|p| text(p, "value"))
            };
            let term = prop("GoTerm")?.strip_prefix("C:")?.to_string();
            let kind = prop("GoEvidenceType")?;
            let (code, by) = kind.split_once(':')?;
            GO_CODES.contains(&code).then(|| GoTerm {
                id: text(x, "id").unwrap_or_default(),
                term,
                code: code.to_string(),
                assigned_by: by.to_string(),
                paper_ids: papers(x),
            })
        })
        .collect()
}

fn papers(v: &Value) -> Vec<String> {
    list(v, "evidences")
        .iter()
        .filter(|e| text(e, "source").as_deref() == Some("PubMed"))
        .filter_map(|e| Some(format!("pmid:{}", text(e, "id")?)))
        .collect()
}

fn interactions(entry: &Value) -> Vec<ProteinInteraction> {
    let mut out: Vec<ProteinInteraction> = of_type(entry, "INTERACTION")
        .flat_map(|c| list(c, "interactions"))
        .filter_map(|i| {
            let (one, two) = (i.get("interactantOne")?, i.get("interactantTwo")?);
            let molecule = |v: &Value| {
                text(v, "chainId").or_else(|| {
                    // An isoform partner is named by its accession suffix.
                    text(v, "uniProtKBAccession").filter(|a| a.contains('-'))
                })
            };
            Some(ProteinInteraction {
                partner: text(two, "uniProtKBAccession")?,
                partner_molecule: molecule(two),
                partner_gene: text(two, "geneName"),
                molecule: molecule(one),
                organism_differs: i
                    .get("organismDiffer")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                experiments: i
                    .get("numberOfExperiments")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                intact_ids: [text(one, "intActId"), text(two, "intActId")]
                    .into_iter()
                    .flatten()
                    .collect(),
            })
        })
        .collect();
    out.sort_by_key(|i| std::cmp::Reverse(i.experiments));
    out
}

const VARIANTS: &[&str] = &["Natural variant", "Mutagenesis", "Alternative sequence"];

fn feature_kind(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "Initiator methionine" => "initiator_methionine",
        "Signal" | "Signal peptide" => "signal",
        "Propeptide" => "propeptide",
        "Transit peptide" => "transit_peptide",
        "Chain" => "chain",
        "Peptide" => "peptide",
        "Topological domain" => "topological_domain",
        "Transmembrane" => "transmembrane",
        "Intramembrane" => "intramembrane",
        "Domain" => "domain",
        "Repeat" => "repeat",
        "Zinc finger" => "zinc_finger",
        "DNA binding" => "dna_binding",
        "Region" => "region",
        "Coiled coil" => "coiled_coil",
        "Motif" => "motif",
        "Active site" => "active_site",
        "Binding site" => "binding_site",
        "Site" => "site",
        "Non-standard residue" => "non_standard_residue",
        "Modified residue" => "modified_residue",
        "Lipidation" => "lipidation",
        "Glycosylation" => "glycosylation",
        "Disulfide bond" => "disulfide_bond",
        "Cross-link" => "cross_link",
        _ => return None,
    })
}

fn features(entry: &Value) -> Vec<ProteinFeature> {
    list(entry, "features")
        .iter()
        .filter_map(|f| {
            let at = |end: &str| f.get("location")?.get(end)?.get("value")?.as_u64();
            let ligand = f.get("ligand");
            Some(ProteinFeature {
                kind: feature_kind(&text(f, "type")?)?,
                start: at("start"),
                end: at("end"),
                molecule: f.get("location").and_then(|l| text(l, "sequence")),
                description: text(f, "description"),
                id: text(f, "featureId"),
                ligand: ligand.and_then(|l| text(l, "name")),
                ligand_id: ligand.and_then(|l| text(l, "id")),
                evidence: evidence(f),
            })
        })
        .collect()
}

fn parse_entry(entry: &Value, matched_by: ProteinMatch) -> Option<ProteinEntry> {
    let head = candidate(entry, matched_by)?;
    let sequence = entry.get("sequence").cloned().unwrap_or_default();
    let number = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64);
    let mut interactions = interactions(entry);
    let interaction_count = interactions.len();
    interactions.truncate(MAX_INTERACTIONS);
    let mut features = features(entry);
    let feature_count = features.len();
    let variant_count = list(entry, "features")
        .iter()
        .filter(|f| text(f, "type").is_some_and(|t| VARIANTS.contains(&t.as_str())))
        .count();
    let pdb_count = list(entry, "uniProtKBCrossReferences")
        .iter()
        .filter(|x| text(x, "database").as_deref() == Some("PDB"))
        .count();
    let mut out = ProteinEntry {
        url: format!("https://www.uniprot.org/uniprotkb/{}/entry", head.accession),
        head,
        synonyms: synonyms_of(entry),
        subcellular_location: locations(entry),
        function: statements(entry, "FUNCTION"),
        go_cellular_component: go_terms(entry),
        length: number(&sequence, "length"),
        mass: number(&sequence, "molWeight"),
        disease: diseases(entry),
        ptm: statements(entry, "PTM"),
        subunit: statements(entry, "SUBUNIT"),
        tissue_specificity: statements(entry, "TISSUE SPECIFICITY"),
        domain: statements(entry, "DOMAIN"),
        interactions,
        interaction_count,
        features: Vec::new(),
        feature_count,
        variant_count,
        pdb_count,
        paper_ids: Vec::new(),
    };
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    {
        let mut cite = |id: &String| {
            if seen.insert(id.clone()) {
                ids.push(id.clone());
            }
        };
        let blocks = [
            &out.subcellular_location,
            &out.function,
            &out.disease,
            &out.ptm,
            &out.subunit,
            &out.tissue_specificity,
            &out.domain,
        ];
        for s in blocks.into_iter().flatten() {
            s.evidence
                .iter()
                .filter_map(|e| e.paper_id.as_ref())
                .for_each(&mut cite);
        }
        for g in &out.go_cellular_component {
            g.paper_ids.iter().for_each(&mut cite);
        }
        for f in &features {
            f.evidence
                .iter()
                .filter_map(|e| e.paper_id.as_ref())
                .for_each(&mut cite);
        }
    }
    features.truncate(MAX_FEATURES);
    out.features = features;
    out.paper_ids = ids;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identifiers_are_classified() {
        let acc = |s: &str| Kind::Accession(s.into());
        assert_eq!(kind("q6p087"), acc("Q6P087"));
        assert_eq!(kind("Q6P087-2"), acc("Q6P087"));
        assert_eq!(kind("A0A024R161"), acc("A0A024R161"));
        assert_eq!(kind("C0HLS1"), acc("C0HLS1"));
        assert_eq!(kind("RUSD3_HUMAN"), Kind::EntryName("RUSD3_HUMAN".into()));
        for s in [
            "RPUSD3",
            "BRCA1",
            "Protein scribble homolog",
            "é",
            "A_B_C",
            "",
        ] {
            assert_eq!(kind(s), Kind::Symbol, "{s}");
        }
    }

    fn entry(acc: &str, gene: &str, synonym: &str, taxon: u64) -> Value {
        json!({
            "primaryAccession": acc, "uniProtkbId": format!("{acc}_X"),
            "organism": {"scientificName": "S", "taxonId": taxon},
            "proteinDescription": {"recommendedName": {"fullName": {"value": "Full name"}}},
            "genes": [{"geneName": {"value": gene}, "synonyms": [{"value": synonym}]}]
        })
    }

    #[test]
    fn a_gene_match_beats_a_synonym_match() {
        let entries = [
            entry("P2", "SCRIB", "", 1),
            entry("P1", "OTHER", "scrib", 1),
        ];
        match several(&entries, Some(1), |e| symbol_match(e, "scrib")) {
            ProteinOutcome::Found(e) => {
                assert_eq!(e.head.accession, "P2");
                assert_eq!(e.head.matched_by, ProteinMatch::Gene);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn candidates_list_the_requested_organism_first_then_by_accession() {
        let entries: Vec<Value> = [("P3", 2), ("P2", 1), ("P1", 2), ("P4", 1)]
            .iter()
            .map(|(a, t)| entry(a, "X", "", *t))
            .collect();
        let c = candidates(&entries, Some(1), |e| symbol_match(e, "x"));
        let order: Vec<&str> = c.iter().map(|c| c.accession.as_str()).collect();
        assert_eq!(order, ["P2", "P4", "P1", "P3"]);
        let many: Vec<Value> = (0..15)
            .map(|i| entry(&format!("P{i:02}"), "X", "", 1))
            .collect();
        match several(&many, Some(1), |e| symbol_match(e, "X")) {
            ProteinOutcome::Ambiguous { candidates, count } => {
                assert_eq!((candidates.len(), count), (10, 15));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn long_lists_are_cut_and_still_counted() {
        let mut e = entry("P1", "X", "", 1);
        let one = |n: u64| {
            json!({"interactantOne": {"uniProtKBAccession": "P1", "intActId": "a"},
                   "interactantTwo": {"uniProtKBAccession": "P2-2", "intActId": "b"},
                   "numberOfExperiments": n, "organismDiffer": true})
        };
        e["comments"] = json!([{"commentType": "INTERACTION",
                                "interactions": (0..30).map(one).collect::<Vec<_>>()}]);
        e["features"] = (0..60)
            .map(|i| json!({"type": if i < 55 { "Domain" } else { "Mutagenesis" }}))
            .collect();
        e["uniProtKBCrossReferences"] = json!([{"database": "PDB"}, {"database": "PDB"}]);
        let p = parse_entry(&e, ProteinMatch::Gene).unwrap();
        assert_eq!((p.interactions.len(), p.interaction_count), (25, 30));
        assert_eq!(p.interactions[0].experiments, 29);
        assert_eq!(p.interactions[0].partner_molecule.as_deref(), Some("P2-2"));
        assert_eq!(
            (p.features.len(), p.feature_count, p.variant_count),
            (50, 55, 5)
        );
        assert_eq!(p.pdb_count, 2);
        assert_eq!(p.features[0].evidence[0].kind, "untagged");
    }

    #[test]
    fn statements_carry_their_evidence_or_say_there_is_none() {
        let e = evidence(&json!({"evidences": [
            {"evidenceCode": "ECO:0000269", "source": "PubMed", "id": "1"},
            {"evidenceCode": "ECO:0000250", "source": "UniProtKB", "id": "P12345"}]}));
        assert_eq!(e[0].kind, "experimental");
        assert_eq!(e[0].paper_id.as_deref(), Some("pmid:1"));
        assert_eq!(e[1].from_protein.as_deref(), Some("P12345"));
        assert_eq!(evidence(&json!({}))[0].kind, "untagged");
    }
}
