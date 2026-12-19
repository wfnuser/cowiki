//! The same offline Rust entry points used by search_pages and hybrid_search.
use cowiki_knowledge::{embeddings, knowledge_index::*};
use rusqlite::Connection;
use std::path::Path;

fn fixture(files: &[(&str, &str)]) -> (tempfile::TempDir, Connection) {
    embeddings::force_local_embedder();
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in files {
        std::fs::write(dir.path().join(name), body).unwrap();
    }
    let mut db = Connection::open_in_memory().unwrap();
    initialize(&mut db).unwrap();
    rebuild_space(&mut db, "s", dir.path()).unwrap();
    (dir, db)
}

fn lexical(db: &Connection, root: &Path, query: &str) -> HybridSearchResult {
    hybrid_search(
        db,
        "s",
        root,
        query,
        &HybridSearchOptions {
            use_vector: Some(false),
            max_hops: Some(0),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn finds_infixes_in_title_body_and_aliases_without_crossing_boundaries() {
    let (dir, db) = fixture(&[
        ("店铺.md", "---\ntype: Note\ntitle: 新商家入驻流程\naliases: [商家开店资料]\n---\n\n# 入驻\n\n## 证件\n需提交营业执照原件。"),
        ("other.md", "# 其他\n\n营业，执照。营业执、执照。\n"),
    ]);
    for query in ["入驻流程", "营业执照", "开店", "营业执照？"] {
        let hits = search(&db, "s", query, 10).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.path.as_str()).collect::<Vec<_>>(),
            ["店铺.md"],
            "{query}"
        );
        let result = lexical(&db, dir.path(), query);
        assert_eq!(result.evidence[0].page_path, "店铺.md", "{query}");
    }
    let hit = &search(&db, "s", "营业执照", 1).unwrap()[0];
    assert!(hit.snippet.contains("营业执照"));
    assert!(!hit.title_match);
    assert!(search(&db, "s", "入驻流程", 1).unwrap()[0].title_match);
    let result = lexical(&db, dir.path(), "营业执照");
    assert!(result.evidence[0].text.contains("营业执照"));
    assert_eq!(result.evidence[0].citation, "店铺.md#L9-L10");
    assert!(search(&db, "s", "营业证件", 10).unwrap().is_empty());
}

#[test]
fn local_projection_does_not_invent_chinese_evidence_for_unrelated_questions() {
    let (dir, db) = fixture(&[
        (
            "venue.md",
            "# 会议场地预约\n\n请向行政部门提交会议室预订申请。",
        ),
        ("clock.md", "# 工作日考勤\n\n上班时间为上午九点至下午五点。"),
        (
            "travel.md",
            "# 国内差旅报销流程\n\n员工需要提供纸质车票和审批记录。",
        ),
    ]);
    let full = |q| hybrid_search(&db, "s", dir.path(), q, &Default::default()).unwrap();
    for query in [
        "黑洞是怎么形成的？",
        "火星有水吗？",
        "种植蔬菜需要哪些工具？",
    ] {
        assert!(full(query).evidence.is_empty(), "{query}");
    }
    assert_eq!(full("出差怎么报销？").evidence[0].page_path, "travel.md");
}

#[test]
fn single_page_updates_deletions_and_rebuilds_stay_scoped_to_the_space() {
    let (dir, mut db) = fixture(&[
        ("guide.md", "# 规格说明\n\n必须采用白色背景。"),
        ("notes.md", "# Plain English\n\nRelease notes"),
    ]);
    rebuild_space(&mut db, "other", dir.path()).unwrap();
    std::fs::write(
        dir.path().join("guide.md"),
        "# 规格说明\n\n必须采用蓝色背景。",
    )
    .unwrap();
    index_paths(
        &mut db,
        "s",
        dir.path(),
        &["guide.md".into(), "notes.md".into()],
    )
    .unwrap();
    assert!(search(&db, "s", "白色背景", 10).unwrap().is_empty());
    assert_eq!(search(&db, "other", "白色背景", 10).unwrap().len(), 1);
    assert_eq!(search(&db, "s", "蓝色背景", 10).unwrap().len(), 1);
    assert!(search(&db, "other", "蓝色背景", 10).unwrap().is_empty());
    assert_eq!(
        search(&db, "s", "release notes", 10).unwrap()[0].path,
        "notes.md"
    );
    std::fs::remove_file(dir.path().join("guide.md")).unwrap();
    refresh_space(&mut db, "s", dir.path()).unwrap();
    assert!(lexical(&db, dir.path(), "蓝色背景").evidence.is_empty());
    rebuild_space(&mut db, "s", dir.path()).unwrap();
    assert_eq!(search(&db, "other", "白色背景", 10).unwrap().len(), 1);
}

#[test]
fn existing_indexes_gain_phrase_search_without_losing_the_embedding_cache() {
    let (_dir, mut db) = fixture(&[("guide.md", "# 会议预约\n\n前台提供访客登记服务。")]);
    let cache = |db: &Connection| {
        db.query_row(
            "SELECT vector_blob FROM embedding_cache LIMIT 1",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .unwrap()
    };
    let original = cache(&db);
    db.execute_batch(
        "DROP TRIGGER han_insert; DROP TRIGGER han_delete; DROP TRIGGER han_update;
                      DROP TABLE han_pending; DROP TABLE han_fts;",
    )
    .unwrap();
    initialize(&mut db).unwrap();
    assert_eq!(search(&db, "s", "访客登记", 1).unwrap()[0].path, "guide.md");
    assert_eq!(cache(&db), original);

    // A writer unaware of the supplementary index can still change a unit.
    db.execute(
        "UPDATE knowledge_units SET aliases_text='会议室预订须知'",
        [],
    )
    .unwrap();
    initialize(&mut db).unwrap();
    assert_eq!(search(&db, "s", "预订须知", 1).unwrap()[0].path, "guide.md");
    db.execute_batch("DROP TABLE han_fts").unwrap();
    repair_if_corrupt(&mut db).unwrap();
    assert_eq!(search(&db, "s", "访客登记", 1).unwrap()[0].path, "guide.md");
    assert_eq!(cache(&db), original);
}

#[test]
fn han_candidates_obey_governance_and_redirect_rules() {
    let (dir, db) = fixture(&[
        ("current.md", "# 申请指南\n\n提供工作证明。"),
        ("legacy.md", "---\ntype: Note\ntitle: 历史签证办理说明\nstatus: deprecated\nredirect_to: current.md\n---\n"),
        ("obsolete.md", "---\ntype: Note\ntitle: 废弃签证办理流程\nstatus: retired\n---\n\n已失效。"),
    ]);
    let hits = search(&db, "s", "签证办理", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "current.md");
    let hits = lexical(&db, dir.path(), "签证办理");
    assert_eq!(hits.evidence.len(), 1);
    assert_eq!(hits.evidence[0].page_path, "current.md");
}

#[test]
fn semantic_providers_and_vector_only_search_can_return_nonliteral_matches() {
    struct FixedModel(&'static str);
    impl embeddings::EmbeddingProvider for FixedModel {
        fn model_name(&self) -> &str {
            self.0
        }
        fn dimension(&self) -> usize {
            2
        }
        fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Ok(vec![vec![1., 0.]; texts.len()])
        }
    }
    let (dir, mut db) = fixture(&[("wifi.md", "# Wi-Fi\n\nConnect to the guest network.")]);
    for name in ["custom-model", embeddings::LOCAL_EMBEDDING_MODEL] {
        let model = FixedModel(name);
        db.execute("DELETE FROM embedding_cache", []).unwrap();
        rebuild_space_with_embedder(&mut db, "s", dir.path(), &model).unwrap();
        for use_lexical in [true, false] {
            let result = hybrid_search_with_embedder(
                &db,
                "s",
                dir.path(),
                "无线网络",
                &HybridSearchOptions {
                    use_lexical: Some(use_lexical),
                    ..Default::default()
                },
                &model,
            )
            .unwrap();
            assert_eq!(
                result.evidence.is_empty(),
                use_lexical && name == embeddings::LOCAL_EMBEDDING_MODEL
            );
        }
    }
}

// Keep exact-match checks separate from ranking and unrelated-query checks.
// Each row names one expected page and an unrelated query for the whole Space.
#[test]
fn offline_chinese_retrieval_corpus() {
    let rows: Vec<[&str; 8]> = include_str!("fixtures/han-search.tsv")
        .lines()
        .skip(1)
        .map(|line| line.split('\t').collect::<Vec<_>>().try_into().unwrap())
        .collect();
    assert_eq!(rows.len(), 12);
    for aliases in [false, true] {
        let (dir, mut db) = fixture(&[]);
        for (index, &[title, body, names, ..]) in rows.iter().enumerate() {
            let extra = if aliases {
                format!("aliases: [{names}]\n")
            } else {
                String::new()
            };
            std::fs::write(
                dir.path().join(format!("{index}.md")),
                format!("---\ntype: Note\ntitle: {title}\n{extra}---\n\n# {title}\n\n{body}\n"),
            )
            .unwrap();
        }
        rebuild_space(&mut db, "s", dir.path()).unwrap();
        let full = |q| hybrid_search(&db, "s", dir.path(), q, &Default::default()).unwrap();
        let mut correct = [0; 2];
        let mut false_positives = 0;
        for (index, &[title, _, _, short, phrase, a, b, unrelated]) in rows.iter().enumerate() {
            let target = format!("{index}.md");
            for query in [title, short, phrase] {
                assert_eq!(
                    search(&db, "s", query, 1).unwrap()[0].path,
                    target,
                    "{query}"
                );
                assert_eq!(
                    lexical(&db, dir.path(), query).evidence[0].page_path,
                    target,
                    "{query}"
                );
                assert_eq!(full(query).evidence[0].page_path, target, "{query}");
            }
            for (group, query) in [a, b].into_iter().enumerate() {
                if full(query)
                    .evidence
                    .first()
                    .is_some_and(|hit| hit.page_path == target)
                {
                    correct[group] += 1;
                }
            }
            false_positives += usize::from(!full(unrelated).evidence.is_empty());
        }
        eprintln!("aliases={aliases} top-1={correct:?} unrelated hits={false_positives}");
        assert!(correct[0] >= if aliases { 12 } else { 8 });
        assert_eq!(correct[1], 12);
        assert!(false_positives <= usize::from(aliases));
    }
}

#[test]
fn excluded_exact_matches_do_not_hide_an_eligible_chinese_answer() {
    let question = "如何报销机票";
    for (meta, scope) in [
        ("status: retired", None),
        ("scope: overseas", Some("domestic")),
    ] {
        let excluded = format!("---\ntype: Note\n{meta}\n---\n\n# 如何报销机票\n\n旧流程。");
        let (dir, db) = fixture(&[
            ("excluded.md", &excluded),
            ("answer.md", "# 差旅指引\n\n国内机票报销请提交行程单。"),
        ]);
        let mut options = HybridSearchOptions {
            max_hops: Some(0),
            use_vector: Some(false),
            scope_filter: scope.map(str::to_owned),
            ..Default::default()
        };
        let result = hybrid_search(&db, "s", dir.path(), question, &options).unwrap();
        assert_eq!(
            result
                .evidence
                .iter()
                .map(|e| e.page_path.as_str())
                .collect::<Vec<_>>(),
            ["answer.md"],
            "{meta}"
        );
        options.scope_filter = None;
        options.exclude_retired = Some(false);
        let visible = hybrid_search(&db, "s", dir.path(), question, &options).unwrap();
        assert!(
            visible
                .evidence
                .iter()
                .any(|e| e.page_path == "excluded.md"),
            "{meta}"
        );
    }
}
