//! The indexes against recorded upstream responses (`fixtures/upstream/`), served by wiremock.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

use std::sync::Arc;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::config_indexes::{LocalSourceConfig, LocalSourceKind};
use fc_core::index::{
    DevKind, DeveloperIndex, DeveloperQuery, GovIndex, GovQuery, IndexedPage, PageSink, PaperQuery,
    PaperSort, ProteinMatch, ProteinOutcome, ResearchIndex, SimilarMode, SimilarQuery,
};
use fc_core::{ErrorCode, PrincipalId, SystemClock};
use fc_docparse::DocumentPool;
use fc_index::Indexes;
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use wiremock::matchers::{header, method, path, path_regex, query_param, query_param_contains};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../../fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn json(name: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_raw(fixture(&format!("upstream/{name}")), "application/json")
}

fn xml(name: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_raw(fixture(&format!("upstream/{name}")), "application/atom+xml")
}

struct Rig {
    server: MockServer,
    config: Config,
}

impl Rig {
    async fn new() -> Self {
        let server = MockServer::start().await;
        let mut config = Config::default();
        let uri = server.uri();
        let b = &mut config.indexes.base_urls;
        b.openalex = format!("{uri}/openalex");
        b.arxiv = format!("{uri}/arxiv");
        b.europepmc = format!("{uri}/epmc");
        b.semantic_scholar = format!("{uri}/s2");
        b.uniprot = format!("{uri}/uniprot");
        b.github = format!("{uri}/github");
        b.ecfr = format!("{uri}/ecfr");
        b.federal_register = format!("{uri}/fr");
        b.courtlistener = format!("{uri}/cl");
        b.govinfo = format!("{uri}/govinfo");
        b.congress = format!("{uri}/congress");
        config.indexes.min_interval_ms = 0;
        config.indexes.timeout_secs = 2;
        Self { server, config }
    }

    fn build(&self) -> Indexes {
        self.build_with(DocumentPool::in_process(&self.config))
    }

    fn build_with(&self, documents: DocumentPool) -> Indexes {
        let fetcher = TargetFetcher::new(&self.config, Arc::new(SystemLookup)).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        Indexes::new(
            &self.config,
            fetcher,
            robots,
            documents,
            Arc::new(SystemClock),
        )
    }

    async fn on(&self, p: &str, response: ResponseTemplate) {
        Mock::given(path(p))
            .respond_with(response)
            .with_priority(10)
            .mount(&self.server)
            .await;
    }

    async fn hits(&self, prefix: &str) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().starts_with(prefix))
            .count()
    }
}

fn me() -> PrincipalId {
    PrincipalId::new("alice")
}

fn papers(query: &str) -> PaperQuery {
    PaperQuery {
        query: query.into(),
        k: 10,
        authors: vec![],
        categories: vec![],
        from: None,
        to: None,
        sort: PaperSort::Relevance,
    }
}

#[tokio::test]
async fn papers_from_three_sources_are_merged() {
    let rig = Rig::new().await;
    rig.on("/openalex/works", json("openalex_search.json"))
        .await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    rig.on("/epmc/search", json("europepmc.json")).await;
    let out = rig
        .build()
        .search_papers(&me(), &papers("diffusion models image synthesis"))
        .await
        .unwrap();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    let beat: Vec<_> = out
        .value
        .iter()
        .filter(|p| p.primary_id == "arxiv:2105.05233")
        .collect();
    assert_eq!(beat.len(), 1, "one paper from two sources is one result");
    let p = beat[0];
    assert_eq!(p.paper_id, "3162926177");
    assert_eq!(p.title, "Diffusion Models Beat GANs on Image Synthesis");
    assert!(p.abstract_text.starts_with("We show that diffusion models"));
    assert_eq!(p.authors[0], "Prafulla Dhariwal");
    assert!(p.categories.contains(&"cs.LG".to_string()));
    assert_eq!(p.created.as_deref(), Some("2021-05-11"));
    assert!(out.value.iter().any(|p| p.primary_id == "pmid:90000001"));
    assert!(out.value.windows(2).all(|w| w[0].score >= w[1].score));
}

#[tokio::test]
async fn one_failing_source_is_reported_and_the_rest_answer() {
    let rig = Rig::new().await;
    rig.on("/openalex/works", ResponseTemplate::new(429)).await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    rig.on(
        "/epmc/search",
        ResponseTemplate::new(200).set_delay(Duration::from_secs(30)),
    )
    .await;
    let out = rig
        .build()
        .search_papers(&me(), &papers("diffusion"))
        .await
        .unwrap();
    assert_eq!(out.value.len(), 1);
    let issues: Vec<String> = out
        .issues
        .iter()
        .map(|i| format!("{} {}", i.source, i.reason))
        .collect();
    assert_eq!(issues, ["openalex rate limited", "europepmc timed out"]);
}

#[tokio::test]
async fn no_source_at_all_is_an_error_not_an_empty_answer() {
    let rig = Rig::new().await;
    for p in ["/openalex/works", "/arxiv/api/query", "/epmc/search"] {
        rig.on(p, ResponseTemplate::new(500)).await;
    }
    let e = rig
        .build()
        .search_papers(&me(), &papers("diffusion"))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BadGateway);
    assert!(e.message.contains("openalex"), "{}", e.message);
}

#[tokio::test]
async fn filters_reach_the_sources_and_are_enforced() {
    let rig = Rig::new().await;
    rig.on("/openalex/works", json("openalex_search.json"))
        .await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    rig.on("/epmc/search", json("europepmc.json")).await;
    let mut q = papers("diffusion");
    q.categories = vec!["cs.LG".into()];
    q.authors = vec!["nichol".into()];
    q.from = Some("2021-01-01".into());
    q.to = Some("2021-12-31".into());
    let out = rig.build().search_papers(&me(), &q).await.unwrap();
    assert_eq!(out.value.len(), 1);
    assert_eq!(out.value[0].primary_id, "arxiv:2105.05233");
    let sent: Vec<String> = rig
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            r.url
                .query_pairs()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&")
        })
        .collect();
    let all = sent.join("\n");
    assert!(
        all.contains("from_publication_date:2021-01-01,to_publication_date:2021-12-31"),
        "{all}"
    );
    assert!(all.contains("cat:cs.LG"), "{all}");
    assert!(all.contains("au:nichol"), "{all}");
    assert!(
        all.contains("FIRST_PDATE:[2021-01-01 TO 2021-12-31]"),
        "{all}"
    );
}

#[tokio::test]
async fn newest_first_puts_undated_papers_last() {
    let rig = Rig::new().await;
    rig.on("/openalex/works", json("openalex_search.json"))
        .await;
    rig.on("/arxiv/api/query", xml("arxiv_search.xml")).await;
    rig.on("/epmc/search", json("europepmc.json")).await;
    let mut q = papers("diffusion");
    q.sort = PaperSort::DateDesc;
    let out = rig.build().search_papers(&me(), &q).await.unwrap();
    let dates: Vec<_> = out.value.iter().map(|p| p.created.clone()).collect();
    assert!(dates.len() > 2);
    assert!(dates.windows(2).all(|w| w[0] >= w[1]), "{dates:?}");
}

#[tokio::test]
async fn semantic_scholar_is_used_only_with_a_key() {
    let mut rig = Rig::new().await;
    rig.on("/openalex/works", json("openalex_search.json"))
        .await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    rig.on("/epmc/search", json("europepmc.json")).await;
    Mock::given(path("/s2/graph/v1/paper/search"))
        .and(header("x-api-key", "k1"))
        .respond_with(json("semantic_scholar.json"))
        .mount(&rig.server)
        .await;
    rig.build()
        .search_papers(&me(), &papers("x y"))
        .await
        .unwrap();
    assert_eq!(rig.hits("/s2").await, 0);
    rig.config.indexes.semantic_scholar_key = "k1".into();
    let out = rig
        .build()
        .search_papers(&me(), &papers("x y"))
        .await
        .unwrap();
    assert!(out.issues.is_empty());
    assert_eq!(rig.hits("/s2").await, 1);
}

#[tokio::test]
async fn a_paper_is_inspected_by_canonical_or_source_id() {
    let rig = Rig::new().await;
    rig.on("/openalex/works/W3162926177", json("openalex_work.json"))
        .await;
    rig.on(
        "/openalex/works/doi:10.48550%2Farxiv.2105.05233",
        json("openalex_work.json"),
    )
    .await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    let ix = rig.build();
    for id in [
        "3162926177",
        "arxiv:2105.05233",
        "doi:10.48550/arXiv.2105.05233",
    ] {
        let view = ix.paper(&me(), id, None).await.unwrap().value.unwrap();
        assert_eq!(view.paper.paper_id, "3162926177", "{id}");
        assert_eq!(view.paper.ids["arxiv"], ["2105.05233"], "{id}");
        assert!(view.passages.is_none());
    }
    // Not an ID at all, and an ID nobody knows.
    assert!(
        ix.paper(&me(), "nonsense", None)
            .await
            .unwrap()
            .value
            .is_none()
    );
    rig.on(
        "/epmc/search",
        ResponseTemplate::new(200).set_body_string("{\"resultList\":{\"result\":[]}}"),
    )
    .await;
    let none = ix.paper(&me(), "pmid:1", None).await.unwrap();
    assert!(none.value.is_none());
}

#[tokio::test]
async fn a_paper_no_source_could_look_up_is_an_error_not_unknown() {
    let rig = Rig::new().await;
    for p in ["/openalex/works/pmid:1", "/epmc/search"] {
        rig.on(p, ResponseTemplate::new(500)).await;
    }
    let e = rig.build().paper(&me(), "pmid:1", None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BadGateway);
}

#[tokio::test]
async fn passages_come_from_open_full_text() {
    let rig = Rig::new().await;
    rig.on("/openalex/works/pmid:90000001", ResponseTemplate::new(404))
        .await;
    rig.on("/epmc/search", json("europepmc.json")).await;
    rig.on(
        "/epmc/PMC9000001/fullTextXML",
        xml("europepmc_fulltext.xml"),
    )
    .await;
    let view = rig
        .build()
        .paper(
            &me(),
            "pmid:90000001",
            Some(("what share was edited by sequencing?", 1)),
        )
        .await
        .unwrap()
        .value
        .unwrap();
    let passages = view.passages.unwrap();
    assert_eq!(passages.len(), 1);
    assert!(passages[0].text.contains("42% of cells"), "{passages:?}");
    assert!(passages[0].score > 0.0);
}

#[tokio::test]
async fn passages_come_from_the_arxiv_pdf() {
    let rig = Rig::new().await;
    rig.on(
        "/openalex/works/doi:10.48550%2Farxiv.2105.05233",
        json("openalex_work.json"),
    )
    .await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    rig.on(
        "/arxiv/pdf/2105.05233",
        ResponseTemplate::new(200).set_body_raw(fixture("docs/report.pdf"), "application/pdf"),
    )
    .await;
    let out = rig
        .build()
        .paper(
            &me(),
            "arxiv:2105.05233",
            Some(("quarterly report revenue", 4)),
        )
        .await
        .unwrap();
    let passages = out.value.unwrap().passages.unwrap();
    assert!(!passages.is_empty(), "{:?}", out.issues);
    assert!(passages.len() <= 4);
}

#[tokio::test]
async fn a_pdf_is_read_by_the_parser_process_and_never_here() {
    let rig = Rig::new().await;
    rig.on(
        "/openalex/works/doi:10.48550%2Farxiv.2105.05233",
        json("openalex_work.json"),
    )
    .await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    rig.on(
        "/arxiv/pdf/2105.05233",
        ResponseTemplate::new(200).set_body_raw(fixture("docs/report.pdf"), "application/pdf"),
    )
    .await;
    // A parser process that dies on every document.
    let broken = DocumentPool::with_worker(
        &rig.config,
        "/bin/sh".into(),
        vec!["-c".into(), "exit 1".into()],
    );
    let out = rig
        .build_with(broken)
        .paper(&me(), "arxiv:2105.05233", Some(("quarterly report", 4)))
        .await
        .unwrap();
    let paper = out.value.unwrap();
    assert_eq!(paper.passages.unwrap(), vec![]);
    assert!(
        out.issues
            .iter()
            .any(|i| i.source == "arxiv PDF" && i.reason == "could not be read"),
        "{:?}",
        out.issues
    );
}

#[tokio::test]
async fn an_open_access_link_is_fetched_under_the_egress_policy() {
    // The third-party PDF link points at loopback. Nothing may be sent there.
    let rig = Rig::new().await;
    let trap = MockServer::start().await;
    let mut work: serde_json::Value =
        serde_json::from_slice(&fixture("upstream/openalex_work.json")).unwrap();
    work["ids"] = serde_json::json!({"openalex": "https://openalex.org/W3162926177"});
    work["doi"] = serde_json::Value::Null;
    work["best_oa_location"]["pdf_url"] = format!("{}/x.pdf", trap.uri()).into();
    rig.on(
        "/openalex/works/W3162926177",
        ResponseTemplate::new(200).set_body_json(&work),
    )
    .await;
    let out = rig
        .build()
        .paper(&me(), "3162926177", Some(("anything", 4)))
        .await
        .unwrap();
    assert_eq!(out.value.unwrap().passages.unwrap(), vec![]);
    assert_eq!(out.issues[0].source, "open-access PDF");
    assert!(trap.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn related_papers_carry_signals_and_a_pool() {
    let rig = Rig::new().await;
    rig.on("/openalex/works/W3162926177", json("openalex_work.json"))
        .await;
    rig.on("/arxiv/api/query", xml("arxiv_id.xml")).await;
    // Neighbors: one cites the seed, and shares a reference with it.
    let seed: serde_json::Value =
        serde_json::from_slice(&fixture("upstream/openalex_work.json")).unwrap();
    let shared = seed["referenced_works"][0].clone();
    let neighbor = |n: u32, title: &str, refs: Vec<serde_json::Value>| {
        serde_json::json!({"id": format!("https://openalex.org/W{n}"), "title": title,
            "ids": {}, "authorships": [], "referenced_works": refs})
    };
    Mock::given(path("/openalex/works"))
        .and(query_param("filter", "cites:W3162926177"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "results": [
            neighbor(1, "Unrelated citing paper", vec![]),
            neighbor(2, "Classifier guidance for synthesis", vec![shared]),
            seed,
        ]})))
        .mount(&rig.server)
        .await;
    Mock::given(path("/openalex/works"))
        .and(query_param_contains("filter", "ids.openalex:"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})))
        .mount(&rig.server)
        .await;
    let ix = rig.build();
    let mut q = SimilarQuery {
        seeds: vec!["3162926177".into(), "arxiv:bogus".into()],
        intent: "classifier guidance".into(),
        mode: SimilarMode::Citers,
        k: 1,
        rerank: true,
    };
    let out = ix.similar(&me(), &q).await.unwrap().value;
    assert_eq!(
        (out.pool_size, out.truncated),
        (2, true),
        "the seed itself is not a result"
    );
    assert_eq!(out.results[0].title, "Classifier guidance for synthesis");
    let s = out.results[0].signals.unwrap();
    assert!((s.structural - 2.0).abs() < 1e-9, "{s:?}");
    assert!((s.semantic - 1.0).abs() < 1e-9);
    assert_eq!(s.seed_overlap, 1);
    assert!(out.note.unwrap().contains("arxiv:bogus"));

    q.mode = SimilarMode::References;
    let out = ix.similar(&me(), &q).await.unwrap().value;
    assert!(out.results.is_empty());
    assert!(out.note.unwrap().contains("references"));
    q.seeds = vec!["nope".into()];
    let out = ix.similar(&me(), &q).await.unwrap().value;
    assert!(out.note.unwrap().contains("nope"));
}

#[tokio::test]
async fn pubmed_seeds_fall_back_to_europe_pmc_links() {
    let rig = Rig::new().await;
    rig.on("/openalex/works/pmid:90000001", ResponseTemplate::new(503))
        .await;
    rig.on("/epmc/search", json("europepmc.json")).await;
    rig.on(
        "/epmc/MED/90000001/citations",
        json("europepmc_citations.json"),
    )
    .await;
    let out = rig
        .build()
        .similar(
            &me(),
            &SimilarQuery {
                seeds: vec!["pmid:90000001".into()],
                intent: "fixture".into(),
                mode: SimilarMode::Citers,
                k: 5,
                rerank: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(out.value.results[0].primary_id, "pmid:90000002");
    assert_eq!(out.issues[0].source, "openalex");
}

async fn uniprot(rig: &Rig, contains: &str, fixture_name: &str) {
    Mock::given(path("/uniprot/uniprotkb/search"))
        .and(query_param_contains("query", contains))
        .respond_with(json(fixture_name).insert_header("x-uniprot-release", "2026_04"))
        .with_priority(1)
        .mount(&rig.server)
        .await;
}

async fn uniprot_default_empty(rig: &Rig) {
    Mock::given(path("/uniprot/uniprotkb/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("{\"results\":[]}")
                .insert_header("x-uniprot-release", "2026_04"),
        )
        .with_priority(20)
        .mount(&rig.server)
        .await;
}

#[tokio::test]
async fn a_protein_is_found_with_its_evidence() {
    let rig = Rig::new().await;
    uniprot(&rig, "accession:Q6P087", "uniprot_Q6P087.json").await;
    uniprot(&rig, "gene_exact:\"RPUSD3\"", "uniprot_Q6P087.json").await;
    uniprot(&rig, "id:RUSD3_HUMAN", "uniprot_Q6P087.json").await;
    uniprot(&rig, "sec_acc:B4DS39", "uniprot_Q6P087.json").await;
    uniprot_default_empty(&rig).await;
    let ix = rig.build();
    for (id, matched) in [
        ("Q6P087", ProteinMatch::Accession),
        ("Q6P087-2", ProteinMatch::Accession),
        ("B4DS39", ProteinMatch::SecondaryAccession),
        ("RUSD3_HUMAN", ProteinMatch::EntryName),
        ("rpusd3", ProteinMatch::Gene),
    ] {
        let id = if id == "rpusd3" { "RPUSD3" } else { id };
        let out = ix.protein(&me(), id, "9606").await.unwrap();
        assert_eq!(out.release, "2026_04");
        let ProteinOutcome::Found(e) = out.outcome else {
            panic!("{id}: {:?}", out.outcome)
        };
        assert_eq!(e.head.matched_by, matched, "{id}");
        assert_eq!(e.head.accession, "Q6P087");
        assert_eq!(e.head.organism.taxon_id, 9606);
        assert_eq!(e.subcellular_location[0].text, "Mitochondrion matrix");
        assert!(e.subcellular_location[1].note);
        assert_eq!(
            e.function[0].evidence[0].paper_id.as_deref(),
            Some("pmid:27667664")
        );
        let go: Vec<&str> = e
            .go_cellular_component
            .iter()
            .map(|g| g.id.as_str())
            .collect();
        assert_eq!(go, ["GO:0005759", "GO:0005739", "GO:0035770"]);
        assert_eq!((e.length, e.variant_count), (Some(351), 6));
        assert_eq!(e.features[0].kind, "transit_peptide");
        assert_eq!(e.feature_count, e.features.len());
        assert_eq!(e.interaction_count, e.interactions.len());
        assert!(e.interaction_count > 1);
        assert!(
            e.interactions
                .windows(2)
                .all(|w| w[0].experiments >= w[1].experiments)
        );
        assert!(e.paper_ids.contains(&"pmid:27974379".to_string()));
    }
}

#[tokio::test]
async fn an_ambiguous_symbol_lists_candidates_and_an_unknown_one_is_not_found() {
    let rig = Rig::new().await;
    uniprot(&rig, "gene_exact:\"SCRIB\"", "uniprot_scrib.json").await;
    uniprot_default_empty(&rig).await;
    let ix = rig.build();
    match ix.protein(&me(), "SCRIB", "9606").await.unwrap().outcome {
        ProteinOutcome::Ambiguous { candidates, count } => {
            assert_eq!(count, 2);
            let acc: Vec<&str> = candidates.iter().map(|c| c.accession.as_str()).collect();
            assert_eq!(acc, ["C0HLS1", "Q14160"]);
        }
        other => panic!("{other:?}"),
    }
    let out = ix.protein(&me(), "no such thing", "9606").await.unwrap();
    assert_eq!(out.outcome, ProteinOutcome::NotFound);
    // A name that only another organism has is never `found`.
    let out = ix.protein(&me(), "SCRIB", "10090").await;
    assert_eq!(
        out.unwrap_err().code,
        ErrorCode::BadRequest,
        "taxon 10090 is unknown here"
    );
}

#[tokio::test]
async fn organisms_resolve_by_id_or_name() {
    let rig = Rig::new().await;
    uniprot(&rig, "gene_exact:\"SCRIB\"", "uniprot_scrib.json").await;
    uniprot_default_empty(&rig).await;
    rig.on(
        "/uniprot/taxonomy/10090",
        ResponseTemplate::new(200).set_body_string("{}"),
    )
    .await;
    rig.on("/uniprot/taxonomy/search", json("uniprot_taxonomy.json"))
        .await;
    let ix = rig.build();
    // The fixture's entries are human, so for mouse they are only candidates.
    match ix.protein(&me(), "SCRIB", "10090").await.unwrap().outcome {
        ProteinOutcome::Ambiguous { count, .. } => assert_eq!(count, 2),
        other => panic!("{other:?}"),
    }
    let e = ix.protein(&me(), "SCRIB", "unicorn").await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BadRequest);
    assert!(
        e.message.starts_with("unknown organism 'unicorn'"),
        "{}",
        e.message
    );
    assert!(ix.protein(&me(), "SCRIB", "homo SAPIENS").await.is_ok());
    // An accession ignores the organism, so a bad one is not even looked up.
    assert!(ix.protein(&me(), "Q6P087", "unicorn").await.is_ok());
}

async fn github(rig: &Rig) {
    Mock::given(path("/github/search/issues"))
        .and(query_param_contains("q", "is:issue"))
        .respond_with(json("github_issues.json"))
        .mount(&rig.server)
        .await;
    Mock::given(path("/github/search/issues"))
        .and(query_param_contains("q", "is:pr is:merged"))
        .respond_with(json("github_pulls.json"))
        .mount(&rig.server)
        .await;
    rig.on("/github/search/repositories", json("github_repos.json"))
        .await;
    rig.on("/github/repos/acme/httpkit", json("github_repo.json"))
        .await;
    rig.on(
        "/github/repos/acme/httpkit/readme",
        ResponseTemplate::new(200).set_body_string(
            "# httpkit\n\nAn HTTP client.\n\n## Retries\n\nConfigure retries with `Retry::new(3)`.",
        ),
    )
    .await;
    rig.on(
        "/github/repos/acme/legacy/readme",
        ResponseTemplate::new(200).set_body_string("# legacy"),
    )
    .await;
}

#[tokio::test]
async fn developer_search_returns_issues_merged_pulls_and_readmes() {
    let rig = Rig::new().await;
    github(&rig).await;
    let mut q = DeveloperQuery::new("how do I configure retries on 429", 10);
    q.passages = 2;
    let out = rig.build().search_developer(&me(), &q).await.unwrap().value;
    let ids: Vec<&str> = out.results.iter().map(|r| r.id.as_str()).collect();
    for want in [
        "issue:acme/httpkit#12",
        "pull_request:acme/httpkit#15",
        "readme:acme/httpkit",
    ] {
        assert!(ids.contains(&want), "{ids:?}");
    }
    assert!(!out.partial);
    assert!(out.repos.is_none() && out.sources.is_none());
    let readme = out
        .results
        .iter()
        .find(|r| r.id == "readme:acme/httpkit")
        .unwrap();
    assert_eq!(readme.license.as_deref(), Some("MIT"));
    assert!(readme.passages[0].text.contains("Retry::new(3)"));
    assert_eq!(
        readme.passages[0].citation_url.as_deref(),
        Some("https://github.com/acme/httpkit#retries")
    );
    let issue = out
        .results
        .iter()
        .find(|r| r.id == "issue:acme/httpkit#12")
        .unwrap();
    assert!(issue.passages[0].text.contains("429"));
    assert!(issue.passages.len() <= 2);
    assert_eq!(
        issue.license.as_deref(),
        Some("MIT"),
        "looked up from the repository"
    );
    // Merged pull requests only.
    let sent = rig.server.received_requests().await.unwrap();
    assert!(
        sent.iter()
            .any(|r| r.url.query().unwrap_or("").contains("is%3Amerged")
                || r.url.query().unwrap_or("").contains("is:merged"))
    );
}

#[tokio::test]
async fn types_limit_what_is_searched() {
    let rig = Rig::new().await;
    github(&rig).await;
    let mut q = DeveloperQuery::new("retries", 10);
    q.types = vec![DevKind::PullRequest];
    let out = rig.build().search_developer(&me(), &q).await.unwrap().value;
    assert!(
        out.results
            .iter()
            .all(|r| r.id.starts_with("pull_request:"))
    );
    assert_eq!(rig.hits("/github/search/repositories").await, 0);
}

#[tokio::test]
async fn repository_filters_scope_every_repository_type() {
    let rig = Rig::new().await;
    github(&rig).await;
    let mut q = DeveloperQuery::new("http client", 10);
    q.license = Some("mit".into());
    q.min_stars = Some(100);
    q.topics = vec!["async".into()];
    let out = rig.build().search_developer(&me(), &q).await.unwrap().value;
    assert!(
        out.results.iter().all(|r| !r.id.contains("legacy")),
        "{:?}",
        out.results
    );
    let searches: Vec<String> = rig
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/github/search/issues")
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.into_owned())
        })
        .collect();
    assert!(
        searches.iter().all(|s| s.contains("repo:acme/httpkit")),
        "{searches:?}"
    );
    assert!(
        !searches.iter().any(|s| s.contains("acme/legacy")),
        "{searches:?}"
    );
}

#[tokio::test]
async fn requested_repositories_are_echoed_with_their_status() {
    let rig = Rig::new().await;
    github(&rig).await;
    rig.on("/github/repos/old/name", json("github_repo.json"))
        .await;
    let mut q = DeveloperQuery::new("retries", 5);
    q.repos = Some(vec![
        "acme/httpkit".into(),
        "old/name".into(),
        "no/such".into(),
        "../x".into(),
    ]);
    q.types = vec![DevKind::Issue];
    let out = rig.build().search_developer(&me(), &q).await.unwrap().value;
    let repos = out.repos.unwrap();
    assert!(repos[0].indexed && repos[0].issue && repos[0].pull_request && repos[0].readme);
    assert_eq!(repos[0].canonical, None);
    assert_eq!(repos[1].canonical.as_deref(), Some("acme/httpkit"));
    assert!(!repos[2].indexed && !repos[3].indexed);
    assert!(
        !out.partial,
        "an unknown repository is an answer, not a failure"
    );
}

#[tokio::test]
async fn github_limits_make_a_partial_answer() {
    let rig = Rig::new().await;
    Mock::given(path("/github/search/issues"))
        .respond_with(ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"))
        .expect(1)
        .mount(&rig.server)
        .await;
    rig.on("/github/search/repositories", json("github_repos.json"))
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig;
    rig.config.indexes.local.dir = dir.path().display().to_string();
    let mut q = DeveloperQuery::new("retries", 5);
    q.types = vec![DevKind::Issue];
    let e = rig.build().search_developer(&me(), &q).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BadGateway, "nothing else was asked for");
}

#[tokio::test]
async fn skills_need_a_token_for_github_and_say_so() {
    let mut rig = Rig::new().await;
    github(&rig).await;
    Mock::given(path("/github/search/code"))
        .and(header("authorization", "Bearer t0k"))
        .respond_with(json("github_code.json"))
        .mount(&rig.server)
        .await;
    rig.on(
        "/github/repos/acme/httpkit/contents/skills/retry/SKILL.md",
        ResponseTemplate::new(200).set_body_string("# Retry\n\nUse retries for 429."),
    )
    .await;
    let mut q = DeveloperQuery::new("retry", 5);
    q.skills_only = true;
    let out = rig.build().search_developer(&me(), &q).await.unwrap();
    assert!(out.value.partial && out.value.results.is_empty());
    assert!(out.issues[0].reason.contains("github_token"));
    rig.config.indexes.github_token = "t0k".into();
    let out = rig.build().search_developer(&me(), &q).await.unwrap();
    assert_eq!(
        out.value.results[0].id,
        "skill:acme/httpkit/skills/retry/SKILL.md"
    );
    assert!(!out.value.partial);
}

#[tokio::test]
async fn crawled_documentation_is_searched_per_principal() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = Rig::new().await;
    github(&rig).await;
    rig.config.indexes.local.dir = dir.path().display().to_string();
    rig.config.indexes.local.sources = vec![LocalSourceConfig {
        id: "httpkit-docs".into(),
        kind: LocalSourceKind::Developer,
        hosts: vec!["docs.example".into()],
        path_prefixes: vec![],
        jurisdiction: String::new(),
    }];
    let ix = rig.build();
    assert!(ix.wants("https://docs.example/retries"));
    assert!(!ix.wants("https://elsewhere.example/retries"));
    ix.offer(
        &me(),
        IndexedPage {
            url: "https://docs.example/retries",
            title: None,
            markdown: "# Retries\n\nCall `with_retry` to configure retries.",
        },
    );
    ix.local().unwrap().flush();
    let mut q = DeveloperQuery::new("configure retries", 5);
    q.types = vec![DevKind::Doc];
    q.sources = Some(vec!["httpkit-docs".into(), "unknown".into()]);
    let out = ix.search_developer(&me(), &q).await.unwrap().value;
    assert_eq!(out.results[0].id, "doc:https://docs.example/retries");
    assert_eq!(out.results[0].title, None);
    assert_eq!(
        out.sources.unwrap(),
        vec![
            ("httpkit-docs".to_string(), true),
            ("unknown".to_string(), false)
        ]
    );
    let bob = PrincipalId::new("bob");
    let out = ix.search_developer(&bob, &q).await.unwrap().value;
    assert!(out.results.is_empty(), "another principal's crawl");
    // Repository filters leave documentation out unless `sources` was sent.
    q.types.clear();
    q.sources = None;
    q.language = Some("Rust".into());
    let out = ix.search_developer(&me(), &q).await.unwrap().value;
    assert!(out.results.iter().all(|r| !r.id.starts_with("doc:")));
}

async fn gov(rig: &Rig) {
    rig.on("/ecfr/api/search/v1/results", json("ecfr.json"))
        .await;
    rig.on("/fr/api/v1/documents.json", json("federal_register.json"))
        .await;
    rig.on("/cl/feed/search/", xml("courtlistener_feed.xml"))
        .await;
}

fn gq(query: &str) -> GovQuery {
    GovQuery {
        query: query.into(),
        k: 10,
        ..GovQuery::default()
    }
}

#[tokio::test]
async fn gov_search_labels_regulations_notices_and_opinions() {
    let rig = Rig::new().await;
    gov(&rig).await;
    let out = rig
        .build()
        .search_gov(&me(), &gq("food allergen labeling"))
        .await
        .unwrap();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    let reg = out
        .value
        .iter()
        .find(|r| r.url.contains("ecfr.gov"))
        .unwrap();
    assert_eq!(
        reg.url,
        "https://www.ecfr.gov/current/title-27/chapter-I/subchapter-A/part-7/subpart-F/section-7.82"
    );
    assert_eq!(
        reg.title,
        "27 CFR 7.82 -- Voluntary disclosure of major food allergens."
    );
    assert!(!reg.description.contains('<'));
    assert_eq!(reg.jurisdiction.as_deref(), Some("us"));
    assert_eq!(reg.cited_as, ["us:cfr:27:7.82", "us:cfr:27:7"]);
    assert!(
        out.value
            .iter()
            .any(|r| r.url.contains("federalregister.gov"))
    );
    let case = out
        .value
        .iter()
        .find(|r| r.url.contains("courtlistener"))
        .unwrap();
    assert_eq!(case.court.as_deref(), Some("scotus"));
    assert_eq!(case.court_type, Some("federal-supreme"));
    assert_eq!(case.cites, ["us:usc:42:1983", "us:us:410:113"]);
    assert!(!case.description.contains("Original document"));
}

#[tokio::test]
async fn court_filters_leave_only_opinions_and_reach_the_source() {
    let rig = Rig::new().await;
    gov(&rig).await;
    let ix = rig.build();
    let mut q = gq("immunity");
    q.court = Some("scotus".into());
    let out = ix.search_gov(&me(), &q).await.unwrap().value;
    assert!(out.iter().all(|r| r.court.as_deref() == Some("scotus")));
    assert_eq!(rig.hits("/ecfr").await + rig.hits("/fr").await, 0);
    q.court = None;
    q.court_type = Some("state-supreme");
    q.jurisdiction = Some("us-ca".into());
    ix.search_gov(&me(), &q).await.unwrap();
    let sent = rig.server.received_requests().await.unwrap();
    let courts: Vec<String> = sent
        .iter()
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "court")
                .map(|(_, v)| v.into_owned())
        })
        .collect();
    assert_eq!(courts, ["scotus", "cal"]);
    // A court outside the requested jurisdiction matches nothing.
    q.court = Some("scotus".into());
    assert!(ix.search_gov(&me(), &q).await.unwrap().value.is_empty());
}

#[tokio::test]
async fn citations_domains_and_bad_input() {
    let rig = Rig::new().await;
    gov(&rig).await;
    let ix = rig.build();
    let mut q = gq("immunity");
    q.cites = vec!["42 U.S.C. § 1983".into()];
    let out = ix.search_gov(&me(), &q).await.unwrap().value;
    assert_eq!(out.len(), 1);
    assert!(out[0].cites.contains(&"us:usc:42:1983".to_string()));
    q.cites = vec!["hello".into()];
    assert_eq!(
        ix.search_gov(&me(), &q).await.unwrap_err().code,
        ErrorCode::BadRequest
    );
    let mut q = gq("food");
    q.domain = Some("ecfr.gov".into());
    let out = ix.search_gov(&me(), &q).await.unwrap().value;
    assert!(!out.is_empty() && out.iter().all(|r| r.url.contains("www.ecfr.gov")));
    q.domain = Some("irs.gov".into());
    assert!(ix.search_gov(&me(), &q).await.unwrap().value.is_empty());
}

#[tokio::test]
async fn keys_add_the_courtlistener_api_and_govinfo() {
    let mut rig = Rig::new().await;
    gov(&rig).await;
    Mock::given(path("/cl/api/rest/v4/search/"))
        .and(header("authorization", "Token cl"))
        .respond_with(json("courtlistener_v4.json"))
        .mount(&rig.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/govinfo/search"))
        .and(query_param("api_key", "gov"))
        .respond_with(json("govinfo.json"))
        .mount(&rig.server)
        .await;
    rig.config.indexes.courtlistener_token = "cl".into();
    rig.config.indexes.api_data_gov_key = "gov".into();
    let out = rig
        .build()
        .search_gov(&me(), &gq("immunity"))
        .await
        .unwrap();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    let case = out
        .value
        .iter()
        .find(|r| r.url.contains("courtlistener"))
        .unwrap();
    assert_eq!(case.court.as_deref(), Some("ca9"));
    assert_eq!(case.cited_as, ["us:f3d:123:456"]);
    assert!(
        out.value
            .iter()
            .any(|r| r.url.contains("govinfo.gov/app/details/"))
    );
    assert_eq!(rig.hits("/cl/feed").await, 0);
}

#[tokio::test]
async fn a_bill_named_in_the_query_comes_from_congress_gov() {
    let mut rig = Rig::new().await;
    gov(&rig).await;
    let bill = |congress: &str| {
        Mock::given(path(format!("/congress/v3/bill/{congress}/hr/3684")))
            .and(query_param("api_key", "gov"))
            .and(query_param("format", "json"))
            .respond_with(json("congress_bill.json"))
    };
    bill("117").mount(&rig.server).await;
    rig.on("/congress/v3/bill/117/s/9", ResponseTemplate::new(404))
        .await;
    rig.config.indexes.base_urls.govinfo = String::new();
    // Without the key the source is off.
    let named = gq("H.R. 3684 and S. 9 of the 117th Congress");
    let out = rig.build().search_gov(&me(), &named).await.unwrap();
    assert!(!out.value.iter().any(|r| r.url.contains("congress.gov")));
    assert_eq!(rig.hits("/congress").await, 0);

    rig.config.indexes.api_data_gov_key = "gov".into();
    let ix = rig.build();
    let out = ix.search_gov(&me(), &named).await.unwrap();
    // The bill that does not exist is no result and no outage.
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    let found: Vec<_> = out
        .value
        .iter()
        .filter(|r| r.url.contains("congress.gov"))
        .collect();
    assert_eq!(found.len(), 1, "{:?}", out.value);
    assert_eq!(
        found[0].url,
        "https://www.congress.gov/bill/117th-congress/house-bill/3684"
    );
    assert_eq!(found[0].title, "Infrastructure Investment and Jobs Act");
    assert_eq!(
        found[0].description,
        "House · introduced 2021-06-04 · Committee on Banking, Housing, and Urban Affairs. \
         Hearings held. Hearings printed: S.Hrg. 117-741."
    );
    // A query that names no bill asks Congress.gov nothing, and court filters leave it out.
    let before = rig.hits("/congress").await;
    ix.search_gov(&me(), &gq("drone registration"))
        .await
        .unwrap();
    let mut courts = named.clone();
    courts.court = Some("scotus".into());
    ix.search_gov(&me(), &courts).await.unwrap();
    assert_eq!(rig.hits("/congress").await, before);
    // A failing Congress.gov is reported like any other source.
    let mut down = gq("H.R. 1 of the 110th Congress");
    rig.on("/congress/v3/bill/110/hr/1", ResponseTemplate::new(500))
        .await;
    down.k = 5;
    let out = ix.search_gov(&me(), &down).await.unwrap();
    assert!(
        out.issues.iter().any(|i| i.source == "congress"),
        "{:?}",
        out.issues
    );
}

#[tokio::test]
async fn a_partial_gov_outage_is_reported() {
    let rig = Rig::new().await;
    gov(&rig).await;
    Mock::given(path_regex("^/fr/.*"))
        .respond_with(ResponseTemplate::new(502))
        .with_priority(1)
        .mount(&rig.server)
        .await;
    let out = rig.build().search_gov(&me(), &gq("food")).await.unwrap();
    assert!(!out.value.is_empty());
    assert_eq!(out.issues[0].source, "federal_register");
}

#[tokio::test]
async fn crawled_gov_pages_say_when_they_were_crawled() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = Rig::new().await;
    gov(&rig).await;
    rig.config.indexes.local.dir = dir.path().display().to_string();
    rig.config.indexes.local.sources = vec![LocalSourceConfig {
        id: "ca".into(),
        kind: LocalSourceKind::Gov,
        hosts: vec!["leginfo.example".into()],
        path_prefixes: vec![],
        jurisdiction: "us-ca".into(),
    }];
    let ix = rig.build();
    ix.offer(
        &me(),
        IndexedPage {
            url: "https://leginfo.example/code",
            title: Some("Health code"),
            markdown: "Allergen labeling follows 21 CFR 101.",
        },
    );
    ix.local().unwrap().flush();
    let mut q = gq("allergen labeling");
    q.jurisdiction = Some("us-ca".into());
    let out = ix.search_gov(&me(), &q).await.unwrap().value;
    let page = out.iter().find(|r| r.url.contains("leginfo")).unwrap();
    assert!(page.updated_at.is_some());
    assert_eq!(page.cites, ["us:cfr:21:101"]);
    assert_eq!(page.jurisdiction.as_deref(), Some("us-ca"));
    assert!(
        out.iter().all(|r| !r.url.contains("ecfr")),
        "federal pages are not Californian"
    );
}

#[tokio::test]
async fn an_unusable_local_index_is_reported_and_the_rest_works() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("taken");
    std::fs::write(&file, "not a directory").unwrap();
    let mut rig = Rig::new().await;
    gov(&rig).await;
    github(&rig).await;
    rig.config.indexes.local.dir = file.display().to_string();
    let ix = rig.build();
    let out = ix.search_gov(&me(), &gq("food")).await.unwrap();
    assert!(!out.value.is_empty());
    assert_eq!(out.issues[0].source, "local index");
    let out = ix
        .search_developer(&me(), &DeveloperQuery::new("retries", 5))
        .await
        .unwrap();
    assert!(out.value.partial && !out.value.results.is_empty());
}
