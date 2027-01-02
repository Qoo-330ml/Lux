use super::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::{
            libraries::LibraryService, metadata_paths::library_item_directory,
            scanner::LibraryScanner,
        },
        config::Config,
        library::LibraryKind,
    };

    #[tokio::test]
    async fn decoded_nfo_cache_serves_the_batch_path_from_memory() {
        use crate::storage::Database;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('nfo-lib', 'NFO', 'MOVIE')")
            .execute(database.pool())
            .await
            .expect("library row");
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, has_available_source
             ) VALUES ('nfo-item', 'nfo-lib', 'MOVIE', 'Item', 'Item', 'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await
        .expect("item row");

        let store = LocalNfoMetadataStore::new(database.clone());
        let details = LocalNfoDetails {
            rating: Some(6.5),
            ..LocalNfoDetails::default()
        };
        store
            .write_item("nfo-item", &[7_u8; 32], &details)
            .await
            .expect("write");
        let ids = vec!["nfo-item".to_owned()];
        let first = store.read_items(&ids).await.expect("batch read");
        assert_eq!(
            first.get("nfo-item").and_then(|details| details.rating),
            Some(6.5)
        );

        // The batch path must hit the decoded cache instead of re-reading the JSON body.
        sqlx::query("UPDATE media_item_nfo_cache SET json = 'not json' WHERE item_id = 'nfo-item'")
            .execute(database.pool())
            .await
            .expect("corrupt json");
        let second = store.read_items(&ids).await.expect("cached batch read");
        assert_eq!(
            second.get("nfo-item").and_then(|details| details.rating),
            Some(6.5)
        );

        sqlx::query("UPDATE media_item_nfo_cache SET fingerprint = ? WHERE item_id = 'nfo-item'")
            .bind(vec![9_u8; 32])
            .execute(database.pool())
            .await
            .expect("new fingerprint");
        assert!(
            store
                .read_items(&ids)
                .await
                .expect("invalidated")
                .is_empty()
        );
    }
    #[test]
    fn decoded_nfo_cache_is_bounded_and_gated_by_the_row_validity() {
        let mut cache = LocalNfoDecodeCache::default();
        let details = LocalNfoDetails {
            rating: Some(8.0),
            ..LocalNfoDetails::default()
        };
        let validity: NfoValidity = (vec![7_u8; 32], 4096, 1_700_000_000);
        cache.insert("item-1", validity.clone(), details);
        assert_eq!(
            cache
                .get("item-1", &validity)
                .and_then(|details| details.rating),
            Some(8.0)
        );
        for (label, changed) in [
            ("fingerprint", (vec![9_u8; 32], 4096, 1_700_000_000)),
            ("byte length", (vec![7_u8; 32], 4097, 1_700_000_000)),
            ("update time", (vec![7_u8; 32], 4096, 1_700_000_001)),
        ] {
            assert!(
                cache.get("item-1", &changed).is_none(),
                "a changed {label} must miss"
            );
        }
        for index in 0..(NFO_DECODE_CACHE_CAPACITY + 8) {
            cache.insert(
                &format!("bulk-{index}"),
                (vec![index as u8; 32], 1, 1),
                LocalNfoDetails::default(),
            );
        }
        assert!(cache.entries.len() <= NFO_DECODE_CACHE_CAPACITY);
        assert!(
            cache.get("item-1", &validity).is_none(),
            "the oldest entries are evicted first"
        );
    }

    #[test]
    fn local_nfo_cache_decodes_legacy_details_and_versioned_semantic_state() {
        let details = LocalNfoDetails::default();
        let legacy = serde_json::to_string(&details).expect("legacy cache json");
        let legacy_cache = decode_local_nfo_cache(&legacy).expect("legacy cache");
        assert_eq!(legacy_cache.details, details);
        assert_eq!(legacy_cache.semantic_fingerprint, None);
        assert_eq!(legacy_cache.relation_fingerprint, None);

        let fingerprint = [7_u8; 32];
        let versioned = encode_local_nfo_cache(&details, Some(&fingerprint), Some(&fingerprint))
            .expect("versioned cache json");
        // Compact format omits empty/null defaults and hex-encodes both 32-byte fingerprints.
        assert!(
            versioned.len() < 240,
            "expected compact versioned cache json (<240 bytes), got {} bytes: {versioned}",
            versioned.len()
        );
        assert!(
            !versioned.contains("null"),
            "empty optional fields must be omitted: {versioned}"
        );
        let versioned_cache = decode_local_nfo_cache(&versioned).expect("versioned cache");
        assert_eq!(versioned_cache.details, details);
        assert_eq!(
            versioned_cache.semantic_fingerprint.as_deref(),
            Some(fingerprint.as_slice())
        );
        assert_eq!(
            versioned_cache.relation_fingerprint.as_deref(),
            Some(fingerprint.as_slice())
        );

        // Legacy byte-array fingerprints and verbose null fields must still decode and compact.
        let legacy_verbose = serde_json::json!({
            "schemaVersion": 2,
            "semanticFingerprint": fingerprint.to_vec(),
            "relationFingerprint": fingerprint.to_vec(),
            "details": {
                "rating": 8.2,
                "votes": null,
                "tagline": null,
                "premiered": null,
                "releaseDate": null,
                "runtime": null,
                "status": null,
                "originalLanguage": null,
                "aired": null,
                "lastAirDate": null,
                "website": null,
                "setName": null,
                "setId": null,
                "certification": null,
                "countries": [],
                "genres": ["Drama"],
                "studios": [],
                "tags": [],
                "providerIds": {},
                "directors": [],
                "writers": [],
                "seasonNumber": null,
                "episodeNumber": null,
                "trailers": []
            }
        })
        .to_string();
        let decoded_legacy =
            decode_local_nfo_cache(&legacy_verbose).expect("legacy array fingerprint cache");
        assert_eq!(decoded_legacy.details.rating, Some(8.2));
        assert_eq!(decoded_legacy.details.genres, vec!["Drama".to_owned()]);
        assert_eq!(
            decoded_legacy.semantic_fingerprint.as_deref(),
            Some(fingerprint.as_slice())
        );
        let compacted = compact_local_nfo_cache_json(&legacy_verbose)
            .expect("legacy verbose cache should compact");
        assert!(compacted.len() * 2 < legacy_verbose.len());
        assert_eq!(compact_local_nfo_cache_json(&compacted), None);
        let decoded_compacted = decode_local_nfo_cache(&compacted).expect("compacted cache");
        assert_eq!(decoded_compacted.details, decoded_legacy.details);
        assert_eq!(
            decoded_compacted.semantic_fingerprint,
            decoded_legacy.semantic_fingerprint
        );
        assert_eq!(
            decoded_compacted.relation_fingerprint,
            decoded_legacy.relation_fingerprint
        );
    }

    #[test]
    fn local_nfo_semantic_fingerprint_ignores_lexical_changes_and_keeps_unknown_xml() {
        let original = br#"<movie><title>Title &amp; text</title><actor sortorder="0" tmdbid="9"><name>Actor</name></actor><extension key="x">preserved</extension><empty/></movie>"#;
        let equivalent = br#"<?xml version="1.0"?>
<movie>
  <!-- ignored editor comment -->
  <title><![CDATA[Title & text]]></title>
  <actor tmdbid='9' sortorder='0'><name>Actor</name></actor>
  <extension key='x'>preserved</extension><empty></empty>
</movie>"#;
        let (original_projection, original_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(original).expect("original NFO");
        let (equivalent_projection, equivalent_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(equivalent)
                .expect("equivalent NFO");
        assert_eq!(original_fingerprint, equivalent_fingerprint);
        assert_eq!(original_projection, equivalent_projection);
        let (_, ordinary_fingerprint) =
            parse_local_nfo_projection_inner(original, false).expect("ordinary projection mode");
        assert!(ordinary_fingerprint.is_empty());

        let bare_root = b"<movie><extension/></movie>";
        let root_with_misc_whitespace = b" \n<movie><extension/></movie>\r\n ";
        let (_, bare_root_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(bare_root).expect("bare root");
        let (_, root_whitespace_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(root_with_misc_whitespace)
                .expect("root surrounding whitespace");
        assert_eq!(bare_root_fingerprint, root_whitespace_fingerprint);

        let pi_crlf = b"<movie><?app data='first\r\nsecond'?></movie>";
        let pi_lf = b"<movie><?app data='first\nsecond'?></movie>";
        let pi_other_target = b"<movie><?other data='first\nsecond'?></movie>";
        let (_, pi_crlf_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(pi_crlf)
                .expect("CRLF processing instruction");
        let (_, pi_lf_fingerprint) = parse_local_nfo_projection_with_semantic_fingerprint(pi_lf)
            .expect("LF processing instruction");
        let (_, pi_other_target_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(pi_other_target)
                .expect("different processing-instruction target");
        assert_eq!(pi_crlf_fingerprint, pi_lf_fingerprint);
        assert_ne!(pi_lf_fingerprint, pi_other_target_fingerprint);

        let lf_content = b"<movie><extension>first\nsecond</extension></movie>";
        let crlf_content = b"<movie><extension>first\r\nsecond</extension></movie>";
        let (_, lf_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(lf_content).expect("LF content");
        let (_, crlf_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(crlf_content)
                .expect("CRLF content");
        assert_eq!(lf_fingerprint, crlf_fingerprint);
        let referenced_lf_content = b"<movie><extension>first&#xA;second</extension></movie>";
        let (_, referenced_lf_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(referenced_lf_content)
                .expect("character-reference LF content");
        assert_eq!(lf_fingerprint, referenced_lf_fingerprint);

        let mixed_one_space = b"<movie><extension>left <child/> right</extension></movie>";
        let mixed_two_spaces = b"<movie><extension>left  <child/> right</extension></movie>";
        let (_, mixed_one_space_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(mixed_one_space)
                .expect("one mixed-content space");
        let (_, mixed_two_spaces_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(mixed_two_spaces)
                .expect("two mixed-content spaces");
        assert_ne!(mixed_one_space_fingerprint, mixed_two_spaces_fingerprint);

        let whitespace_cdata = b"<movie><extension><![CDATA[ \n  ]]><child/></extension></movie>";
        let whitespace_text = b"<movie><extension> \n  <child/></extension></movie>";
        let (_, whitespace_cdata_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(whitespace_cdata)
                .expect("CDATA formatting whitespace");
        let (_, whitespace_text_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(whitespace_text)
                .expect("text formatting whitespace");
        assert_eq!(whitespace_cdata_fingerprint, whitespace_text_fingerprint);

        let preserved_cdata =
            b"<movie xml:space=\"preserve\"><extension><![CDATA[ \n  ]]><child/></extension></movie>";
        let preserved_text =
            b"<movie xml:space=\"preserve\"><extension> \n  <child/></extension></movie>";
        let (_, preserved_cdata_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(preserved_cdata)
                .expect("preserved CDATA whitespace");
        let (_, preserved_text_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(preserved_text)
                .expect("preserved text whitespace");
        assert_eq!(preserved_cdata_fingerprint, preserved_text_fingerprint);

        let preserved_one_space =
            b"<movie xml:space=\"preserve\"><extension> <child/></extension></movie>";
        let preserved_two_spaces =
            b"<movie xml:space=\"preserve\"><extension>  <child/></extension></movie>";
        let (_, preserved_one_space_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(preserved_one_space)
                .expect("one preserved space");
        let (_, preserved_two_spaces_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(preserved_two_spaces)
                .expect("two preserved spaces");
        assert_ne!(
            preserved_one_space_fingerprint,
            preserved_two_spaces_fingerprint
        );

        let default_one_space = b"<movie><extension> <child/></extension></movie>";
        let default_two_spaces = b"<movie><extension>  <child/></extension></movie>";
        let (_, default_one_space_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(default_one_space)
                .expect("one element-only formatting space");
        let (_, default_two_spaces_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(default_two_spaces)
                .expect("two element-only formatting spaces");
        assert_eq!(
            default_one_space_fingerprint,
            default_two_spaces_fingerprint
        );
        let reset_preserve = b"<movie xml:space=\"preserve\"><extension xml:space=\"default\"> <child/></extension></movie>";
        let reset_default = b"<movie xml:space=\"preserve\"><extension xml:space=\"default\">  <child/></extension></movie>";
        let (_, reset_preserve_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(reset_preserve)
                .expect("nested xml:space default");
        let (_, reset_default_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(reset_default)
                .expect("nested xml:space default formatting");
        assert_eq!(reset_preserve_fingerprint, reset_default_fingerprint);

        let attribute_lf = b"<movie><extension value=\"line\nbreak\"/></movie>";
        let attribute_crlf = b"<movie><extension value=\"line\r\nbreak\"/></movie>";
        let attribute_char_ref = b"<movie><extension value=\"line&#xA;break\"/></movie>";
        let (_, attribute_lf_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(attribute_lf)
                .expect("literal LF attribute");
        let (_, attribute_crlf_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(attribute_crlf)
                .expect("literal CRLF attribute");
        let (_, attribute_char_ref_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(attribute_char_ref)
                .expect("character-reference LF attribute");
        assert_eq!(attribute_lf_fingerprint, attribute_crlf_fingerprint);
        assert_ne!(attribute_lf_fingerprint, attribute_char_ref_fingerprint);

        let attribute_literal_tab = b"<movie><extension value=\"left\tright\"/></movie>";
        let attribute_char_ref_tab = b"<movie><extension value=\"left&#x9;right\"/></movie>";
        let (_, attribute_literal_tab_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(attribute_literal_tab)
                .expect("literal TAB attribute");
        let (_, attribute_char_ref_tab_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(attribute_char_ref_tab)
                .expect("character-reference TAB attribute");
        assert_ne!(
            attribute_literal_tab_fingerprint,
            attribute_char_ref_tab_fingerprint
        );

        let equivalent_attribute_refs = b"<movie><extension value=\"A&amp;B&#10;C\"/></movie>";
        let equivalent_numeric_attribute_refs =
            b"<movie><extension value=\"A&#38;B&#xA;C\"/></movie>";
        let (_, equivalent_attribute_ref_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(equivalent_attribute_refs)
                .expect("named attribute references");
        let (_, equivalent_numeric_attribute_ref_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(equivalent_numeric_attribute_refs)
                .expect("numeric attribute references");
        assert_eq!(
            equivalent_attribute_ref_fingerprint,
            equivalent_numeric_attribute_ref_fingerprint
        );

        let duplicate_attribute = b"<movie><extension key=\"x\" key=\"y\"/></movie>";
        assert!(matches!(
            parse_local_nfo_projection_with_semantic_fingerprint(duplicate_attribute),
            Err(NfoError::Xml(_))
        ));
        assert!(matches!(
            parse_local_nfo_projection_with_semantic_fingerprint(
                b"<!DOCTYPE movie [<!ENTITY secret 'value'>]><movie><extension>&secret;</extension></movie>"
            ),
            Err(NfoError::DocTypeNotAllowed)
        ));
        let escaped_unknown_name = b"<movie><extension>&amp;missing;</extension></movie>";
        let cdata_unknown_name = b"<movie><extension><![CDATA[&missing;]]></extension></movie>";
        let (_, escaped_unknown_name_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(escaped_unknown_name)
                .expect("escaped literal entity-like text");
        let (_, cdata_unknown_name_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(cdata_unknown_name)
                .expect("CDATA literal entity-like text");
        assert_eq!(
            escaped_unknown_name_fingerprint,
            cdata_unknown_name_fingerprint
        );
        let undeclared_entity = b"<movie><extension>&missing;</extension></movie>";
        assert!(matches!(
            parse_local_nfo_projection_with_semantic_fingerprint(undeclared_entity),
            Err(NfoError::Xml(_))
        ));
        assert!(matches!(
            parse_local_nfo_projection(undeclared_entity),
            Err(NfoError::Xml(_))
        ));
        assert!(matches!(
            parse_local_nfo_projection_with_semantic_fingerprint(b"<movie><extension></movie>"),
            Err(NfoError::Xml(_))
        ));

        let projection_source = b"<movie><title>  Lead <emphasis>ignored</emphasis> tail  </title><plot>  Intro <b>omitted</b> outro  </plot></movie>";
        let established_projection =
            parse_local_nfo_projection(projection_source).expect("established projection");
        let (semantic_projection, _) =
            parse_local_nfo_projection_with_semantic_fingerprint(projection_source)
                .expect("semantic projection");
        // Both projection paths keep untrimmed XML text events while accumulating
        // so character/entity references and CDATA preserve adjacent spaces and
        // trim consistently at element close.
        assert_eq!(
            established_projection.metadata.title.as_deref(),
            Some("Lead  tail")
        );
        assert_eq!(
            semantic_projection.metadata.title.as_deref(),
            Some("Lead  tail")
        );
        assert_eq!(
            established_projection.metadata.overview.as_deref(),
            Some("Intro  outro")
        );
        assert_eq!(
            semantic_projection.metadata.overview.as_deref(),
            Some("Intro  outro")
        );

        for changed in [
            br#"<movie><title>Title &amp; text</title><actor sortorder="0" tmdbid="9"><name>Actor</name></actor><extension key="y">preserved</extension><empty/></movie>"#.as_slice(),
            br#"<movie><title>Title &amp; text</title><actor sortorder="0" tmdbid="9"><name>Actor</name></actor><extension key="x">changed</extension><empty/></movie>"#.as_slice(),
            br#"<movie><title>Title &amp; text</title><actor sortorder="0" tmdbid="9"><name>Actor</name></actor><extension key="x">preserved<child/></extension><empty/></movie>"#.as_slice(),
            br#"<movie><title>Changed &amp; text</title><actor sortorder="0" tmdbid="9"><name>Actor</name></actor><extension key="x">preserved</extension><empty/></movie>"#.as_slice(),
        ] {
            let (_, changed_fingerprint) =
                parse_local_nfo_projection_with_semantic_fingerprint(changed)
                    .expect("changed NFO");
            assert_ne!(original_fingerprint, changed_fingerprint);
        }
    }

    #[tokio::test]
    async fn nfo_reads_are_bounded_and_reject_non_regular_files() {
        let directory = tempfile::tempdir().expect("temp dir");
        let missing = directory.path().join("missing.nfo");
        assert!(
            read_nfo_bounded(&missing)
                .await
                .expect("missing file")
                .is_none()
        );

        let small = directory.path().join("small.nfo");
        tokio::fs::write(&small, b"<movie><title>ok</title></movie>")
            .await
            .expect("write nfo");
        assert_eq!(
            read_nfo_bounded(&small).await.expect("small nfo"),
            Some(b"<movie><title>ok</title></movie>".to_vec())
        );

        let oversized = directory.path().join("oversized.nfo");
        tokio::fs::write(&oversized, vec![b'x'; MAX_LOCAL_NFO_BYTES + 1])
            .await
            .expect("write oversized nfo");
        assert!(matches!(
            read_nfo_bounded(&oversized).await,
            Err(NfoWriteError::TooLarge(_))
        ));

        assert!(matches!(
            read_nfo_bounded(directory.path()).await,
            Err(NfoWriteError::Io { .. })
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nfo_reads_do_not_block_on_a_fifo() {
        let directory = tempfile::tempdir().expect("temp dir");
        let fifo = directory.path().join("pipe.nfo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should run");
        assert!(status.success(), "mkfifo should succeed");

        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_nfo_bounded(&fifo))
                .await
                .expect("reading a FIFO must not block");
        assert!(matches!(result, Err(NfoWriteError::Io { .. })));
    }

    #[tokio::test]
    async fn shared_episode_nfo_projection_is_cached_per_page_and_keeps_errors_typed()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let root = directory.path().join("media");
        let show = root.join("Show");
        fs::create_dir_all(&show).await?;
        fs::write(show.join("S01E01.mkv"), b"one").await?;
        fs::write(show.join("S01E02.mkv"), b"two").await?;
        fs::write(
            show.join("episode.nfo"),
            b"<episodedetails><title>Shared episode metadata</title></episodedetails>",
        )
        .await?;
        let other_show = root.join("Other");
        fs::create_dir_all(&other_show).await?;
        fs::write(other_show.join("S01E01.mkv"), b"other").await?;
        fs::write(
            other_show.join("episode.nfo"),
            b"<episodedetails><title>Independent episode metadata</title></episodedetails>",
        )
        .await?;
        let database = Database::connect(&config).await?;
        let service = NfoWriteService::new(database);
        let root_path = root.to_string_lossy().into_owned();
        let request = |item_id: &str, filename: &str| {
            (
                item_id.to_owned(),
                Some(1),
                StoredMediaWritebackContext {
                    item_type: "EPISODE".to_owned(),
                    source: Some(StoredMediaSourcePath {
                        source_id: format!("source-{item_id}"),
                        item_id: item_id.to_owned(),
                        probe_status: "DONE".to_owned(),
                        root_path: root_path.clone(),
                        relative_path: format!("Show/{filename}"),
                    }),
                },
            )
        };

        let (_, season_a, context_a) = request("episode-1", "S01E01.mkv");
        let (_, season_b, context_b) = request("episode-2", "S01E02.mkv");
        let cache = LocalNfoProjectionCache::default();
        let (first, second) = tokio::join!(
            service
                .read_item_projection_with_writeback_context_cached(season_a, &context_a, &cache,),
            service
                .read_item_projection_with_writeback_context_cached(season_b, &context_b, &cache,),
        );
        let (projection_a, loaded_a) = first?;
        let (projection_b, loaded_b) = second?;
        let projection_a = projection_a.ok_or("shared episode sidecar was not found")?;
        let projection_b = projection_b.ok_or("shared episode sidecar was not found")?;
        assert_eq!(
            projection_a.metadata.title.as_deref(),
            Some("Shared episode metadata")
        );
        assert_eq!(
            projection_b.metadata.title.as_deref(),
            Some("Shared episode metadata")
        );
        assert_ne!(loaded_a, loaded_b, "shared sidecar should be loaded once");

        let (_, _, context_other) = request("episode-other", "../Other/S01E01.mkv");
        let (other_projection, loaded_other) = service
            .read_item_projection_with_writeback_context_cached(Some(1), &context_other, &cache)
            .await?;
        assert!(
            loaded_other,
            "a different canonical sidecar gets its own initializer"
        );
        assert_eq!(
            other_projection.and_then(|projection| projection.metadata.title),
            Some("Independent episode metadata".to_owned())
        );

        fs::write(
            show.join("episode.nfo"),
            b"<episodedetails><title>Updated page metadata</title></episodedetails>",
        )
        .await?;
        let next_page_cache = LocalNfoProjectionCache::default();
        let (next_a, next_b) = tokio::join!(
            service.read_item_projection_with_writeback_context_cached(
                season_a,
                &context_a,
                &next_page_cache,
            ),
            service.read_item_projection_with_writeback_context_cached(
                season_b,
                &context_b,
                &next_page_cache,
            ),
        );
        for result in [next_a, next_b] {
            let (projection, _) = result?;
            assert_eq!(
                projection.and_then(|projection| projection.metadata.title),
                Some("Updated page metadata".to_owned())
            );
        }

        fs::write(show.join("episode.nfo"), b"<episodedetails><title>Broken").await?;
        let error_cache = LocalNfoProjectionCache::default();
        let (error_a, error_b) = tokio::join!(
            service.read_item_projection_with_writeback_context_cached(
                season_a,
                &context_a,
                &error_cache,
            ),
            service.read_item_projection_with_writeback_context_cached(
                season_b,
                &context_b,
                &error_cache,
            ),
        );
        assert!(matches!(error_a, Err(NfoWriteError::Nfo(_))));
        assert!(matches!(error_b, Err(NfoWriteError::Nfo(_))));
        Ok(())
    }

    #[tokio::test]
    async fn no_op_nfo_write_reuses_the_file_stamp_fingerprint()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("movie.nfo");
        fs::write(&target, b"<movie><title>Example</title></movie>").await?;

        let write =
            write_nfo_atomically_with_rewriter(&target, |original| Ok(original.to_vec()), None)
                .await?;

        assert!(!write.changed);
        assert_eq!(
            write.file_fingerprint,
            Some(nfo_fingerprint(&target).await?)
        );
        Ok(())
    }

    #[tokio::test]
    async fn nfo_projection_reuses_a_preloaded_writeback_context()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let root = directory.path().join("Movies");
        fs::create_dir_all(&root).await?;
        fs::write(root.join("Example.Movie.2020.mkv"), b"fixture").await?;
        fs::write(
            root.join("Example.Movie.2020.nfo"),
            b"<movie><title>Example Movie</title></movie>",
        )
        .await?;
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String = sqlx::query_scalar("SELECT id FROM media_items LIMIT 1")
            .fetch_one(database.pool())
            .await?;
        let contexts = database
            .list_media_item_writeback_contexts_by_ids(std::slice::from_ref(&item_id))
            .await?;
        let context = contexts.get(&item_id).ok_or("writeback context")?;
        let writer = NfoWriteService::new(database.clone());

        database.reset_query_count();
        let from_context = writer
            .read_item_projection_with_writeback_context(None, context)
            .await?
            .ok_or("NFO projection from context")?;
        assert_eq!(
            from_context.metadata.title.as_deref(),
            Some("Example Movie")
        );
        assert_eq!(database.query_count(), 0);

        database.reset_query_count();
        let from_item = writer
            .read_item_projection(&item_id)
            .await?
            .ok_or("NFO projection from item")?;
        assert_eq!(from_item.details, from_context.details);
        assert_eq!(database.query_count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn probe_nfo_write_reuses_context_and_preserves_source_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let root = directory.path().join("Movies");
        fs::create_dir_all(&root).await?;
        fs::write(root.join("Example.Movie.2020.mkv"), b"fixture").await?;
        let target = root.join("movie.nfo");
        fs::write(
            &target,
            b"<movie><title>Example</title><custom>keep</custom></movie>",
        )
        .await?;
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let (item_id, source_id): (String, String) =
            sqlx::query_as("SELECT item_id, id FROM media_sources LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        let probe = MediaProbeResult {
            container: Some("mkv".to_owned()),
            source_size: Some(100),
            duration_ticks: Some(600_000_000),
            bitrate: Some(500_000),
            streams: vec![],
        };
        sqlx::query("UPDATE media_items SET sort_title = ?, added_at = 0 WHERE id = ?")
            .bind("00 example movie")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(r#"{"images":{"writeToMetadata":true}}"#)
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let writer =
            NfoWriteService::new_with_config_dir(database.clone(), config.config_dir.clone());
        database.reset_query_count();
        assert!(
            writer
                .write_item_probe_details(&item_id, &source_id, &probe)
                .await?
        );
        assert_eq!(
            database.query_count(),
            3,
            "item context with write policy, cache freshness and combined state sync"
        );
        let content = fs::read_to_string(&target).await?;
        assert!(content.contains("<custom>keep</custom>"));
        assert!(content.contains("<sorttitle>00 example movie</sorttitle>"));
        assert!(content.contains("<dateadded>1970-01-01 00:00:00</dateadded>"));
        assert!(root.join("movie.nfo").exists());
        let mirror = library_item_directory(&config.config_dir, &item_id)?.join("movie.nfo");
        assert_eq!(fs::read_to_string(&mirror).await?, content);

        database.reset_query_count();
        assert!(
            writer
                .write_item_probe_details(&item_id, &source_id, &probe)
                .await?
        );
        assert_eq!(
            database.query_count(),
            1,
            "an unchanged NFO skips mirror policy lookup and state sync"
        );
        assert_eq!(fs::read_to_string(&target).await?, content);
        assert_eq!(fs::read_to_string(&mirror).await?, content);

        database.reset_query_count();
        writer
            .write_item_movie_nfo(
                &item_id,
                &MovieNfoMetadata {
                    base: NfoMetadata {
                        title: Some("Example with details".to_owned()),
                        ..NfoMetadata::default()
                    },
                    ..MovieNfoMetadata::default()
                },
            )
            .await?;
        assert_eq!(
            database.query_count(),
            3,
            "movie item context with write policy, cache freshness and combined state sync"
        );
        let movie_content = fs::read_to_string(&target).await?;
        assert!(
            movie_content.contains("<sorttitle>00 example movie</sorttitle>"),
            "{movie_content}"
        );
        assert!(
            movie_content.contains("<dateadded>1970-01-01 00:00:00</dateadded>"),
            "{movie_content}"
        );

        database.reset_query_count();
        assert!(
            !writer
                .write_item_probe_details(&item_id, "wrong-source", &probe)
                .await?
        );
        assert_eq!(database.query_count(), 1);
        assert_eq!(fs::read_to_string(&target).await?, movie_content);

        sqlx::query("UPDATE media_items SET item_type = 'VIDEO' WHERE id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        assert!(
            !writer
                .write_item_probe_details(&item_id, &source_id, &probe)
                .await?
        );
        assert!(
            !writer
                .write_item_probe_details("missing-item", &source_id, &probe)
                .await?
        );
        writer
            .write_item_movie_nfo(
                &item_id,
                &MovieNfoMetadata {
                    base: NfoMetadata {
                        title: Some("Video item".to_owned()),
                        ..NfoMetadata::default()
                    },
                    ..MovieNfoMetadata::default()
                },
            )
            .await?;
        let video_nfo = fs::read_to_string(root.join("Example.Movie.2020.nfo")).await?;
        assert!(!video_nfo.contains("<sorttitle>"), "{video_nfo}");
        assert!(!video_nfo.contains("<dateadded>"), "{video_nfo}");

        sqlx::query("UPDATE media_items SET item_type = 'MOVIE', removed_at = 1 WHERE id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        fs::remove_file(&target).await?;
        fs::remove_file(root.join("Example.Movie.2020.nfo")).await?;
        writer
            .write_item_movie_nfo(
                &item_id,
                &MovieNfoMetadata {
                    base: NfoMetadata {
                        title: Some("Removed movie".to_owned()),
                        ..NfoMetadata::default()
                    },
                    ..MovieNfoMetadata::default()
                },
            )
            .await?;
        let removed_movie_nfo = fs::read_to_string(&target).await?;
        assert!(
            !removed_movie_nfo.contains("<sorttitle>"),
            "{removed_movie_nfo}"
        );
        assert!(
            !removed_movie_nfo.contains("<dateadded>"),
            "{removed_movie_nfo}"
        );
        fs::write(&target, &movie_content).await?;
        fs::write(&mirror, &movie_content).await?;

        sqlx::query("UPDATE media_items SET removed_at = NULL WHERE id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE filesystem_entries SET relative_path = 'Example.strm' WHERE id = (SELECT filesystem_entry_id FROM media_sources WHERE id = ?)")
            .bind(&source_id).execute(database.pool()).await?;
        assert!(
            !writer
                .write_item_probe_details(&item_id, &source_id, &probe)
                .await?
        );
        sqlx::query("DELETE FROM media_sources WHERE id = ?")
            .bind(&source_id)
            .execute(database.pool())
            .await?;
        assert!(
            !writer
                .write_item_probe_details(&item_id, &source_id, &probe)
                .await?
        );
        assert_eq!(fs::read_to_string(&target).await?, movie_content);
        Ok(())
    }

    fn mutate_target(path: &Path) -> std::io::Result<()> {
        std::fs::write(path, b"<movie><title>external</title></movie>")
    }

    #[tokio::test]
    async fn concurrent_change_is_rejected_before_atomic_replace() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("movie.nfo");
        tokio::fs::write(&target, b"<movie><title>old</title></movie>")
            .await
            .expect("initial nfo");

        let result = write_nfo_atomically_with_hook(
            &target,
            &NfoMetadata {
                title: Some("new".to_owned()),
                ..NfoMetadata::default()
            },
            Some(mutate_target),
        )
        .await;

        assert!(matches!(
            result,
            Err(NfoWriteError::ConcurrentModification(_))
        ));
        let content = tokio::fs::read_to_string(&target).await.expect("target");
        assert!(content.contains("external"));
    }

    #[tokio::test]
    async fn atomic_nfo_write_is_marked_for_watcher_suppression() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("movie.nfo");
        write_movie_nfo_atomically(
            &target,
            &MovieNfoMetadata {
                base: NfoMetadata {
                    title: Some("movie".to_owned()),
                    ..NfoMetadata::default()
                },
                ..MovieNfoMetadata::default()
            },
        )
        .await
        .expect("write nfo");

        assert!(
            crate::application::images::should_suppress_internal_image_write(&target).await,
            "the watcher should recognize Lux-owned NFO writes"
        );
        tokio::fs::write(&target, b"<movie><title>external edit</title></movie>")
            .await
            .expect("external edit");
        assert!(
            !crate::application::images::should_suppress_internal_image_write(&target).await,
            "an external edit should invalidate the internal-write marker"
        );
    }

    #[test]
    fn nfo_tag_elements_feed_the_item_tag_list() {
        let details = parse_local_nfo_details(
            br#"<movie><title>Tags</title><tag>  Sci-Fi  </tag>
                <tag>Sci-Fi</tag><tag>Director's Cut</tag>
                <tag>   </tag><tag></tag><genre>Drama</genre></movie>"#,
        )
        .expect("parse tag elements");

        assert_eq!(details.tags, ["Sci-Fi", "Director's Cut"]);
        assert_eq!(details.genres, ["Drama"]);
    }

    #[test]
    fn nfo_tag_elements_follow_the_bounded_detail_rules() {
        let mut xml = String::from("<movie>");
        for index in 0..(MAX_MOVIE_NFO_DETAILS_ITEMS + 8) {
            xml.push_str(&format!("<tag>tag-{index}</tag>"));
        }
        xml.push_str("</movie>");
        let details = parse_local_nfo_details(xml.as_bytes()).expect("bounded tag parse");
        assert_eq!(details.tags.len(), MAX_MOVIE_NFO_DETAILS_ITEMS);
        assert_eq!(details.tags.first().map(String::as_str), Some("tag-0"));
        assert_eq!(details.tags.last().map(String::as_str), Some("tag-63"));
        assert!(
            !details.tags.iter().any(|tag| tag == "tag-64"),
            "tag values stop at the shared detail item bound"
        );

        let oversized = format!(
            "<movie><tag>{}</tag></movie>",
            "x".repeat(MAX_MOVIE_NFO_DETAILS_TEXT_BYTES + 1)
        );
        let error = parse_local_nfo_details(oversized.as_bytes())
            .expect_err("an oversized tag is rejected like the other detail fields");
        assert!(matches!(error, NfoError::FieldTooLarge));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_atomic_writes_to_one_nfo_are_serialized() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("movie.nfo");
        tokio::fs::write(&target, b"<movie><title>initial</title></movie>")
            .await
            .expect("initial NFO");
        let barrier = Arc::new(tokio::sync::Barrier::new(17));
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..16 {
            let target = target.clone();
            let barrier = Arc::clone(&barrier);
            tasks.spawn(async move {
                barrier.wait().await;
                write_nfo_atomically(
                    &target,
                    &NfoMetadata {
                        title: Some(format!("title-{index}")),
                        ..NfoMetadata::default()
                    },
                )
                .await
            });
        }
        barrier.wait().await;

        while let Some(result) = tasks.join_next().await {
            result.expect("NFO writer task").expect(
                "concurrent writers must wait instead of reporting concurrent modification",
            );
        }
        let final_nfo = tokio::fs::read_to_string(&target).await.expect("final NFO");
        assert!(final_nfo.contains("<title>title-"));
    }

    #[test]
    fn oversized_metadata_text_is_rejected_instead_of_being_dropped() {
        let value = Some("x".repeat(513));
        let result = normalize_metadata_text(value, 512);

        assert!(matches!(
            result,
            Err(NfoWriteError::InvalidMetadata(message)) if message == "metadata field is too long"
        ));
    }

    #[tokio::test]
    async fn series_without_season_folder_reads_tvshow_nfo_and_skips_root_level_without_path_outside_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let writer = NfoWriteService::new(database);
        let root = directory.path().join("Shows");
        let flat_show = root.join("Flat Show (2025)");
        fs::create_dir_all(&flat_show).await?;
        fs::write(
            flat_show.join("Flat.Show.S01E01.strm"),
            b"http://example.invalid/stream\n",
        )
        .await?;
        fs::write(
            flat_show.join("tvshow.nfo"),
            b"<tvshow><title>Flat Show</title></tvshow>",
        )
        .await?;
        fs::write(
            root.join("Stray.S01E01.strm"),
            b"http://example.invalid/stream\n",
        )
        .await?;

        let root_path = root.to_string_lossy().into_owned();
        let flat_context = StoredMediaWritebackContext {
            item_type: "SERIES".to_owned(),
            source: Some(StoredMediaSourcePath {
                source_id: "src-flat".to_owned(),
                item_id: "ep-flat".to_owned(),
                probe_status: "DONE".to_owned(),
                root_path: root_path.clone(),
                relative_path: "Flat Show (2025)/Flat.Show.S01E01.strm".to_owned(),
            }),
        };
        let cache = LocalNfoProjectionCache::default();
        let (projection, _) = writer
            .read_item_projection_with_writeback_context_cached(None, &flat_context, &cache)
            .await?;
        assert_eq!(
            projection.and_then(|item| item.metadata.title),
            Some("Flat Show".to_owned())
        );

        let root_context = StoredMediaWritebackContext {
            item_type: "SERIES".to_owned(),
            source: Some(StoredMediaSourcePath {
                source_id: "src-root".to_owned(),
                item_id: "ep-root".to_owned(),
                probe_status: "DONE".to_owned(),
                root_path,
                relative_path: "Stray.S01E01.strm".to_owned(),
            }),
        };
        let (root_cached, _) = writer
            .read_item_projection_with_writeback_context_cached(None, &root_context, &cache)
            .await?;
        assert!(root_cached.is_none());
        let root_uncached = writer
            .read_item_projection_with_writeback_context(None, &root_context)
            .await?;
        assert!(root_uncached.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn read_item_projection_returns_none_for_root_series_and_missing_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let shows_root = directory.path().join("Shows");
        let movies_root = directory.path().join("Movies");
        let movie_dir = movies_root.join("Missing Source (2020)");
        fs::create_dir_all(&shows_root).await?;
        fs::create_dir_all(&movie_dir).await?;
        fs::write(
            shows_root.join("Stray.S01E01.strm"),
            b"http://example.invalid/stray\n",
        )
        .await?;
        fs::write(movie_dir.join("Missing.Source.2020.mkv"), b"movie").await?;

        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let shows_lib = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(shows_lib.id, shows_root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(shows_lib.id)
            .await?;
        let series_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'SERIES' LIMIT 1",
        )
        .bind(shows_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;

        let movies_lib = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(movies_lib.id, movies_root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(movies_lib.id)
            .await?;
        let movie_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
        )
        .bind(movies_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE filesystem_entries
             SET is_missing = 1
             WHERE id IN (SELECT filesystem_entry_id FROM media_sources WHERE item_id = ?)",
        )
        .bind(&movie_id)
        .execute(database.pool())
        .await?;

        let writer = NfoWriteService::new(database);
        assert!(writer.read_item_projection(&series_id).await?.is_none());
        assert!(writer.read_item_projection(&movie_id).await?.is_none());

        let missing_context = StoredMediaWritebackContext {
            item_type: "MOVIE".to_owned(),
            source: None,
        };
        let cache = LocalNfoProjectionCache::default();
        assert!(
            writer
                .read_item_projection_with_writeback_context(None, &missing_context)
                .await?
                .is_none()
        );
        assert_eq!(
            writer
                .read_item_projection_with_writeback_context_cached(None, &missing_context, &cache)
                .await?,
            (None, false)
        );
        assert!(matches!(
            writer
                .write_item_series_nfo(&series_id, &super::MovieNfoMetadata::default())
                .await,
            Err(NfoWriteError::ItemNotFound)
        ));
        assert!(matches!(
            writer
                .write_item_nfo(&movie_id, &super::NfoMetadata::default())
                .await,
            Err(NfoWriteError::ItemNotFound)
        ));
        Ok(())
    }

    #[test]
    fn rewrite_nfo_with_root_normalizes_self_closing_root_tag()
    -> Result<(), Box<dyn std::error::Error>> {
        let patch = super::NfoMetadata {
            title: Some("第二季".to_owned()),
            ..super::NfoMetadata::default()
        };
        let season = super::rewrite_nfo_with_root(b"<movie />", &patch, "season", true)?;
        let season_text = String::from_utf8(season)?;
        assert!(season_text.starts_with("<season"), "{season_text}");
        assert!(season_text.ends_with("</season>"), "{season_text}");
        assert!(!season_text.contains("<movie"), "{season_text}");
        assert!(
            season_text.contains("<title>第二季</title>"),
            "{season_text}"
        );

        let episode = super::rewrite_nfo_with_root(b"<movie/>", &patch, "episodedetails", true)?;
        let episode_text = String::from_utf8(episode)?;
        assert!(
            episode_text.starts_with("<episodedetails>"),
            "{episode_text}"
        );
        assert!(
            episode_text.ends_with("</episodedetails>"),
            "{episode_text}"
        );

        let movie = super::rewrite_nfo_with_root(b"<custom />", &patch, "movie", false)?;
        let movie_text = String::from_utf8(movie)?;
        assert!(movie_text.starts_with("<custom"), "{movie_text}");
        assert!(movie_text.ends_with("</custom>"), "{movie_text}");
        Ok(())
    }

    #[test]
    fn parse_local_nfo_allows_many_predefined_entities_while_bounding_structural_events() {
        let repeated_quotes = "&quot;".repeat(32_768);
        let repeated_apos = "&apos;".repeat(32_768);
        let interleaved = "a&quot;".repeat(25_000);

        for (label, payload, expected_suffix) in [
            (
                "32768 repeated &quot;",
                format!(
                    "<episodedetails><title>第 99 集</title><plot>剧情开始{repeated_quotes}</plot><season>1</season><episode>99</episode></episodedetails>"
                ),
                "\"\"\"",
            ),
            (
                "32768 repeated &apos;",
                format!("<movie><title>Episode</title><plot>Intro{repeated_apos}</plot></movie>"),
                "'''",
            ),
            (
                "interleaved text and entities",
                format!("<movie><title>Interleaved</title><plot>{interleaved}</plot></movie>"),
                "a\"a\"",
            ),
        ] {
            let projection = parse_local_nfo_projection(payload.as_bytes())
                .unwrap_or_else(|error| panic!("{label} should parse cleanly: {error}"));
            assert!(
                projection.metadata.title.is_some(),
                "{label} should preserve title"
            );

            let (semantic_projection, semantic_fp) =
                parse_local_nfo_projection_with_semantic_fingerprint(payload.as_bytes())
                    .unwrap_or_else(|error| {
                        panic!("{label} should parse with semantic fingerprint: {error}")
                    });
            assert!(!semantic_fp.is_empty(), "{label} should emit semantic fp");
            let overview = semantic_projection
                .metadata
                .overview
                .as_deref()
                .unwrap_or_default();
            assert!(
                overview.ends_with(expected_suffix),
                "{label} should decode entity text in semantic mode"
            );
        }

        let too_many_tags = format!("<movie>{}</movie>", "<x/>".repeat(MAX_LOCAL_NFO_EVENTS + 1));
        let error = parse_local_nfo_projection(too_many_tags.as_bytes())
            .expect_err("excessive structural XML elements must still fail with TooManyEvents");
        assert!(matches!(error, NfoError::TooManyEvents));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn metadata_only_writes_nfo_probe_and_edits_to_custom_metadata_dir_on_readonly_media()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let custom_metadata_dir = temp_dir.path().join("custom-metadata");
        let media_root = temp_dir.path().join("media");
        let movie_dir = media_root.join("Inception (2010)");
        fs::create_dir_all(&movie_dir).await?;
        let video_path = movie_dir.join("Inception.2010.mkv");
        fs::write(&video_path, b"video").await?;
        let existing_ro_nfo = movie_dir.join("movie.nfo");
        fs::write(
            &existing_ro_nfo,
            "<movie><title>Original RO</title><customtag>keep-me</customtag></movie>",
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(library.id, media_root.to_str().ok_or("utf8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let (movie_id, source_id): (String, String) = sqlx::query_as(
            "SELECT mi.id, ms.id
             FROM media_items mi
             JOIN media_sources ms ON ms.item_id = mi.id
             WHERE mi.library_id = ? AND mi.item_type = 'MOVIE'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;

        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(r#"{"metadataWriteTarget":"METADATA_ONLY"}"#)
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;

        // Lock down the media directory as strictly read-only.
        std::fs::set_permissions(&existing_ro_nfo, std::fs::Permissions::from_mode(0o444))?;
        std::fs::set_permissions(&movie_dir, std::fs::Permissions::from_mode(0o555))?;
        std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o555))?;

        let nfo_service =
            NfoWriteService::new_with_metadata_dir(database.clone(), custom_metadata_dir.clone());
        let metadata_service = MetadataWriteService::new_with_metadata_dir(
            database.clone(),
            custom_metadata_dir.clone(),
        );

        let write_result = async {
            let edit_result = metadata_service
                .write_item_metadata(
                    &movie_id,
                    MetadataWriteRequest {
                        title: "盗梦空间".to_owned(),
                        original_title: Some("Inception".to_owned()),
                        overview: Some("梦境 heist".to_owned()),
                        production_year: Some(2010),
                        locked_fields: BTreeSet::new(),
                    },
                )
                .await?;
            assert_eq!(edit_result.title, "盗梦空间");

            let mut video_details = BTreeMap::new();
            video_details.insert("width".to_owned(), serde_json::json!(3840));
            video_details.insert("height".to_owned(), serde_json::json!(2160));
            let probed = nfo_service
                .write_item_probe_details(
                    &movie_id,
                    &source_id,
                    &MediaProbeResult {
                        container: Some("matroska".to_owned()),
                        source_size: Some(1024),
                        duration_ticks: Some(88_800_000_000),
                        bitrate: Some(12_000_000),
                        streams: vec![MediaStreamResult {
                            stream_index: 0,
                            stream_type: StreamType::Video,
                            codec: Some("hevc".to_owned()),
                            language: None,
                            title: None,
                            is_default: true,
                            is_forced: false,
                            details: video_details,
                        }],
                    },
                )
                .await?;
            assert!(probed);

            let projection = nfo_service
                .read_item_projection(&movie_id)
                .await?
                .expect("metadata-only projection");
            assert_eq!(projection.metadata.title.as_deref(), Some("盗梦空间"));
            assert!(nfo_service.item_has_nfo(&movie_id).await?);

            // Re-running local NFO enrichment against the read-only media directory must read the
            // authoritative metadata-dir NFO instead of clobbering the user's edit with the stale RO NFO.
            let enricher = crate::application::metadata::MetadataEnricher::new(database.clone())
                .with_metadata_dir(custom_metadata_dir.clone());
            enricher.enrich_movie_library(library.id).await?;
            let stored_title: String =
                sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
                    .bind(&movie_id)
                    .fetch_one(database.pool())
                    .await?;
            assert_eq!(stored_title, "盗梦空间");

            Ok::<(), Box<dyn std::error::Error>>(())
        }
        .await;

        // Restore permissions before assertions so TempDir cleanup always succeeds.
        let _ = std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&movie_dir, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&existing_ro_nfo, std::fs::Permissions::from_mode(0o644));

        write_result?;

        let metadata_nfo = crate::application::metadata_paths::library_item_directory_at_root(
            &custom_metadata_dir,
            &movie_id,
        )?
        .join("movie.nfo");
        let metadata_nfo_content = fs::read_to_string(&metadata_nfo).await?;
        assert!(metadata_nfo_content.contains("<title>盗梦空间</title>"));
        assert!(metadata_nfo_content.contains("<customtag>keep-me</customtag>"));
        assert!(metadata_nfo_content.contains("<fileinfo>"));
        assert_eq!(
            fs::read_to_string(&existing_ro_nfo).await?,
            "<movie><title>Original RO</title><customtag>keep-me</customtag></movie>"
        );
        Ok(())
    }

    #[test]
    fn local_nfo_decode_cache_evicts_least_recently_used_in_o1_generation_order() {
        let mut cache = super::LocalNfoDecodeCache::default();
        let validity = |idx: usize| (vec![idx as u8], idx as i64, idx as i64);
        let details = |idx: usize| LocalNfoDetails {
            tagline: Some(format!("tag-{idx}")),
            ..Default::default()
        };
        for idx in 0..super::NFO_DECODE_CACHE_CAPACITY {
            cache.insert(&format!("item-{idx}"), validity(idx), details(idx));
        }
        // Touch item-0 so item-1 becomes the least recently used entry.
        let hit = cache.get("item-0", &validity(0));
        assert_eq!(hit.and_then(|d| d.tagline), Some("tag-0".to_owned()));

        // Inserting one more item must evict item-1, while keeping item-0 hot.
        let next_idx = super::NFO_DECODE_CACHE_CAPACITY;
        cache.insert(
            &format!("item-{next_idx}"),
            validity(next_idx),
            details(next_idx),
        );
        assert!(cache.get("item-0", &validity(0)).is_some());
        assert!(cache.get("item-1", &validity(1)).is_none());

        cache.forget("item-0");
        assert!(cache.get("item-0", &validity(0)).is_none());
    }
}
