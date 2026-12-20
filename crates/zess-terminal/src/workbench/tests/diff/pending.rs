use super::*;

#[test]
fn project_diff_keeps_the_predicted_hunk_until_git_confirms_or_rejects_it() {
    for succeeds in [false, true] {
        let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            "first\ncontext\nsecond\n",
            "new first\ncontext\nnew second\n",
        );
        let frame = project_frame_with_deletion(&mut workbench, &state, "first");
        let positions =
            |frame: &Frame| ["new first", "context", "new second"].map(|line| hit(frame, line));
        let original = positions(&frame);
        let has_marker = |frame: &Frame, line: &str, style: &str| {
            let row = hit(frame, line).1;
            frame.rows[usize::from(row)]
                .spans
                .iter()
                .any(|span| span.style == style)
        };
        assert!(has_marker(&frame, "new first", "added.marker"));
        assert!(has_marker(&frame, "new second", "added.marker"));
        command(&mut workbench, &state, "git.sidebar.focus-editor");
        command(&mut workbench, &state, "git.diff.stage-hunk");
        let [
            DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            },
        ] = workbench.documents.requests()[..]
        else {
            panic!("the selected hunk should produce one stage request");
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            workbench.poll_syntax();
            let frame = workbench.render(&state, 100, 12).unwrap();
            assert_eq!(positions(&frame), original);
            assert!(has_marker(&frame, "new second", "added.marker"));
            if has_marker(&frame, "new first", "added.marker.staged") {
                break;
            }
            assert!(has_marker(&frame, "new first", "added.marker"));
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut effects = Vec::new();
        assert!(
            workbench
                .native("git.diff.unstage-hunk", Value::Null, &state, &mut effects)
                .is_err()
        );
        assert!(effects.is_empty());

        let receipt = if succeeds {
            let written = index_snapshot("alpha.txt", "written", "new first\ncontext\nsecond\n");
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                index: written.index,
                text: written.text,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &["alpha.txt"], &["alpha.txt"], &["alpha.txt"]),
                    None,
                )),
            }
        } else {
            DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::message("index changed"),
            }
        };
        workbench.apply_document(receipt, &state).unwrap();
        workbench.poll_syntax();
        assert_eq!(
            workbench.documents.position(7, 1).unwrap().0,
            if succeeds { 2 } else { 0 }
        );
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(positions(&frame), original);
        let marker = if succeeds {
            "added.marker.staged"
        } else {
            "added.marker"
        };
        assert!(has_marker(&frame, "new first", marker));
        assert!(has_marker(&frame, "new second", "added.marker"));
    }
}

#[test]
fn staging_a_project_hunk_moves_to_the_next_change_only_after_success() {
    for succeeds in [false, true] {
        let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            "first\ncontext\nsecond\n",
            "new first\ncontext\nnew second\n",
        );
        project_frame_with_deletion(&mut workbench, &state, "first");
        command(&mut workbench, &state, "git.sidebar.focus-editor");
        command(&mut workbench, &state, "git.diff.stage-hunk");
        let [
            DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            },
        ] = workbench.documents.requests()[..]
        else {
            panic!("expected a stage request")
        };
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, 0);

        let receipt = if succeeds {
            let written = index_snapshot("alpha.txt", "written", "new first\ncontext\nsecond\n");
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                index: written.index,
                text: written.text,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &["alpha.txt"], &["alpha.txt"], &["alpha.txt"]),
                    None,
                )),
            }
        } else {
            DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::message("index changed"),
            }
        };
        workbench.apply_document(receipt, &state).unwrap();
        assert_eq!(
            workbench.documents.position(7, 1).unwrap().0,
            if succeeds { 2 } else { 0 }
        );
    }
}
