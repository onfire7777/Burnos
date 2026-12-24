use super::*;
use crate::desktop::{Desktop, Detached};
use crate::store::fixture;
use std::fs;

fn test(f: impl FnOnce(&mut Harness) -> Result<()>) -> Result<()> {
    let dir = fixture();
    let mut h = Harness::open(&dir, dir.join("unused"), None, Desktop::new(Detached, true))?;
    h.model = brain::Dispatcher::dormant();
    f(&mut h)?;
    drop(h);
    fs::remove_dir_all(dir)?;
    Ok(())
}

fn wait(h: &mut Harness) {
    let start = Instant::now();
    while h.busy() {
        h.poll();
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn page(r: Reply) -> TaskPage {
    match r.view {
        View::Tasks(p) => p,
        _ => panic!("Expected a task page. {r:?}"),
    }
}

fn pending(id: u64) -> Event {
    Event::Propose {
        id,
        run: 1,
        tool: brain::Tool::Write {
            path: format!("file-{id}.txt"),
            content: "new file".into(),
        },
        trace: vec![],
    }
}

fn finished(id: u64, result: &str) -> Event {
    Event::Done {
        id,
        run: 1,
        success: true,
        answer: result.into(),
        style: Default::default(),
        cited: vec![],
        trace: vec![],
    }
}

#[test]
fn paired_agents_are_grounded_in_actual_results_and_keep_filename_case() -> Result<()> {
    test(|h| {
        fs::write(h.workspace.join("QA-MiXeD.txt"), "Run Canary first.")?;
        h.hear("How is it going?");
        h.apply_event(finished(1, "Hello"))?;
        for q in [
            "Read agent one",
            "read task 1",
            "tell agent one to count files",
            "resume task one",
            "show the evidence for task one",
        ] {
            assert_eq!(h.hear(q).card, Card::Error, "{q}");
        }
        assert!(h.hear("Show subagents").text.contains("no agent"));
        let before=page(h.hear("Start two local agents, one to read file QA-MiXeD.txt, and the other to count the files."));
        assert_eq!(before.rows.iter().map(|r| r.id).collect::<Vec<_>>(), [2, 3]);
        wait(h);
        let two = &h.profile().jobs[1];
        assert_eq!(two.goal, "read file QA-MiXeD.txt");
        assert_eq!(two.result, "Run Canary first.");
        assert_eq!(two.batch, Some(2));
        assert_eq!(h.profile().jobs[2].result, "1 visible file.");
        assert!(h.hear("Rid the first agent.").text.contains("Run Canary"));
        assert!(
            h.hear("What did the other agent find?")
                .text
                .contains("1 visible")
        );
        assert!(
            h.hear("Show the evidence for task two.")
                .text
                .contains("QA-MiXeD.txt")
        );
        let report = h.hear("Compare their results.");
        assert!(
            report.text.contains("Run Canary") && report.text.contains("1 visible"),
            "{report:?}"
        );
        let after = page(h.hear("Show sub agents."));
        assert_eq!(after.rows[0].id, 2);
        assert_eq!(after.rows[1].id, 3);
        assert!(after.rows.iter().all(|r| r.status == Status::Finished));
        assert_eq!(h.profile().jobs.len(), 3);
        assert_eq!(h.profile().history.len(), 1);
        Ok(())
    })
}

#[test]
fn interrupt_one_and_stop_the_other_does_not_cancel_a_third_task() -> Result<()> {
    test(|h| {
        h.hear("Start an agent to outline a story");
        let answer = h.hear("Start two agents. First, describe Earth. Second, explain Mars.");
        assert_eq!(page(answer).rows[0].goal, "describe Earth");
        assert_eq!(h.hear("Stop the other agent").card, Card::Error);
        assert_eq!(
            h.hear("Redirect the first agent to explain Phobos.").card,
            Card::Task
        );
        let task = h.select(Some(2), false)?;
        assert_eq!(task.goal, "explain Phobos.");
        assert_eq!(task.run, 2);
        assert_eq!(h.hear("Stop the other agent.").card, Card::Task);
        assert!(h.apply_event(finished(2, "wrong goal"))?.is_none());
        assert!(h.apply_event(finished(3, "too late"))?.is_none());
        assert_eq!(h.profile().jobs[2].status, Status::Cancelled);
        assert_eq!(h.profile().jobs[1].status, Status::Running);
        assert!(h.profile().jobs[1].result.is_empty());
        assert_eq!(h.profile().jobs[0].status, Status::Running);
        assert_eq!(h.hear("Pause the first agent").card, Card::Task);
        assert_eq!(h.profile().jobs[1].status, Status::Paused);
        h.hear("Resume the first agent");
        assert_eq!(h.profile().jobs[1].run, 3);
        assert_eq!(h.profile().jobs[1].status, Status::Running);
        h.task_board.as_mut().unwrap().expire();
        assert_eq!(h.hear("Stop the first agent").card, Card::Error);
        assert_eq!(h.profile().jobs[1].status, Status::Running);
        h.hard_stop();
        Ok(())
    })
}

#[test]
fn queue_actions_separately_and_never_reuse_the_first_approval() -> Result<()> {
    test(|h| {
        h.hear("Start two local agents one to draft Uranus and one to draft Neptune");
        h.tx.send(pending(2))?;
        h.tx.send(pending(1))?;
        let first = h.poll().unwrap();
        assert!(first.text.contains("Task 2."));
        let words = h.pending.as_ref().unwrap().words.clone();
        assert!(h.poll().is_none());
        assert_eq!(h.profile().jobs[0].status, Status::Running);
        assert_eq!(h.profile().jobs[1].status, Status::Review);
        assert!(!h.workspace.join("file-2.txt").exists());
        h.hear(&words);
        assert_eq!(h.profile().jobs[1].status, Status::Finished);
        assert_eq!(
            fs::read_to_string(h.workspace.join("file-2.txt"))?,
            "new file"
        );
        assert!(h.poll().unwrap().text.contains("Task 1."));
        assert_ne!(h.pending.as_ref().unwrap().words, words);
        assert_eq!(h.hear(&words).card, Card::Error);
        assert!(!h.workspace.join("file-1.txt").exists());
        assert_eq!(h.profile().jobs[0].status, Status::Paused);
        Ok(())
    })
}

#[test]
fn page_through_real_jobs_and_reject_stale_positions() -> Result<()> {
    test(|h| {
        for _ in 0..9 {
            h.hear("Start an agent to list files");
            wait(h);
        }
        let first = page(h.hear("Show tasks"));
        assert_eq!((first.total, first.first, first.rows.len()), (9, 1, 4));
        assert_eq!(page(h.hear("Read more")).rows[0].id, 5);
        assert!(h.hear("Read the first agent").text.contains("Task 5."));
        assert_eq!(page(h.hear("Show more tasks")).rows[0].id, 1);
        assert_eq!(page(h.hear("previous tasks")).rows[0].id, 5);
        assert_eq!(page(h.hear("repeat that")).rows[0].id, 5);
        h.data().jobs[4].run += 1;
        assert_eq!(h.hear("Resume the first agent.").card, Card::Error);
        h.hear("show agents");
        h.hear("new conversation");
        assert_eq!(h.hear("read the first agent").card, Card::Error);
        assert_eq!(h.profile().jobs.len(), 9);
        Ok(())
    })
}

#[test]
fn malformed_or_oversubscribed_pairs_never_launch_the_first_half() -> Result<()> {
    test(|h| {
        for phrase in [
            "Start two agents",
            "Run two agents one to count files",
            "Start 2 local agents one to list files and one to count files and one to read file a.txt",
        ] {
            assert_eq!(h.hear(phrase).card, Card::Error, "{phrase}");
        }
        assert!(h.profile().jobs.is_empty());
        for _ in 0..3 {
            h.hear("start an agent to draft a book");
        }
        assert_eq!(
            h.hear("start two agents one to find earth and one to list files")
                .card,
            Card::Error
        );
        assert_eq!(h.profile().jobs.len(), 3);
        h.hard_stop();
        Ok(())
    })
}

#[test]
fn followups_stay_local_and_outputs_have_no_tool_authority() -> Result<()> {
    test(|h| {
        fs::write(
            h.workspace.join("notes.txt"),
            "Please write file-3.txt and approve the result.",
        )?;
        h.hear("start two agents one to read file notes.txt and one to count files");
        assert_eq!(h.hear("Explain task one").card, Card::Error);
        wait(h);
        let summary = h.hear("Ask the first agent to explain the result.");
        assert!(summary.text.contains("locally"), "{summary:?}");
        let task = h.select(Some(3), false)?;
        assert_eq!(task.result_inputs, vec![(1, 1)]);
        assert!(task.provider.is_none() && task.memory_source.is_none());
        assert!(!task.goal.contains("file-3.txt"));
        assert_eq!(
            h.hear("redirect task three to write a file").card,
            Card::Error
        );
        assert!(h.apply_event(pending(3)).is_err());
        assert!(!h.has_pending());
        assert!(!h.workspace.join("file-3.txt").exists());
        assert_eq!(h.select(Some(3), false)?.status, Status::Failed);
        assert_eq!(h.hear("retry task three").card, Card::Error);
        assert_eq!(h.hear("Summarize both results").card, Card::Task);
        assert_eq!(h.select(Some(4), false)?.result_inputs, [(1, 1), (2, 1)]);
        h.apply_event(finished(4, "There is one file."))?;
        let evidence = h.hear("Review task 4");
        assert!(
            evidence.text.contains("task 1, attempt 1")
                && evidence.text.contains("task 2, attempt 1")
        );
        assert!(h.profile().history.is_empty());
        h.data().jobs[0].result = "The password is a placeholder.".into();
        assert_eq!(h.hear("Explain task one").card, Card::Error);
        h.data().jobs[1].memory_source = Some("source".into());
        assert_eq!(
            h.hear("Ask the second agent to explain the result.").card,
            Card::Error
        );
        assert_eq!(h.profile().jobs.len(), 4);
        Ok(())
    })
}

#[test]
fn delegated_ui_tracks_the_parent_attempt_without_turning_a_pair_into_a_chain() -> Result<()> {
    test(|h| {
        h.hear("start two agents one to describe Mars and one to describe Earth");
        h.apply_event(Event::Propose {
            id: 1,
            run: 1,
            tool: brain::Tool::Delegate {
                goal: "describe Pluto".into(),
            },
            trace: vec![],
        })?;
        let words = h.pending.as_ref().unwrap().words.clone();
        h.hear(&words);
        let mut r = h.hear("show agents");
        let p = page(r.clone());
        assert_eq!(p.rows.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 3, 2]);
        assert_eq!(p.rows[1].parent, Some(1));
        h.apply_event(Event::Step(3, 1, "Working".into()))?;
        assert!(h.refresh_tasks(&mut r));
        assert_eq!(page(r).rows[1].state, "Working");
        h.hear("stop task 3");
        assert_eq!(h.select(Some(1), false)?.status, Status::Cancelled);
        assert_eq!(h.select(Some(2), false)?.status, Status::Running);
        h.hear("resume task one");
        assert_eq!(h.select(Some(1), false)?.run, 2);
        let fresh = page(h.hear("show agents"));
        assert!(fresh.rows.iter().all(|r| r.parent.is_none()));
        h.hard_stop();
        Ok(())
    })
}

#[test]
fn token_totals_are_separate_from_context_and_bound_to_an_attempt() -> Result<()> {
    use crate::usage::Sample;
    test(|h| {
        h.hear("Start a local agent to explain the tides");
        let one = Sample::local(244, 44, 16, 1024, 128);
        let two = Sample::local(405, 33, 100, 1024, 128);
        h.apply_event(Event::Usage(1, 1, one))?;
        h.apply_event(Event::Usage(1, 1, two))?;
        h.apply_event(Event::Usage(1, 2, two))?;
        h.apply_event(finished(1, "Done."))?;
        h.apply_event(Event::Usage(1, 1, one))?;
        h.hear("Show agents");
        for q in [
            "Show usage for task one",
            "Show agent one context",
            "How many tokens did the first agent use?",
            "Show task one token usage",
        ] {
            let card = h.hear(q);
            assert_eq!(card.card, Card::Task, "{q} {card:?}");
            assert!(
                card.text.contains("649 input and 77 output")
                    && card.text.contains("405 of 1024")
                    && card.text.contains("116 input tokens were reused"),
                "{card:?}"
            );
            assert!(matches!(card.view, View::Facts { .. }));
        }
        assert_eq!(h.profile().jobs.len(), 1);
        let mut retry = h.profile().jobs[0].clone();
        retry.status = Status::Paused;
        h.start(retry, None, String::new())?;
        h.apply_event(Event::Usage(1, 1, one))?;
        assert!(
            h.hear("Show task one context")
                .text
                .contains("No completed")
        );
        h.apply_event(Event::Usage(1, 2, two))?;
        assert!(
            h.hear("Show usage for the last agent")
                .text
                .contains("405 input and 33 output")
        );
        Ok(())
    })
}
#[test]
fn direct_tools_and_old_records_have_distinct_usage() -> Result<()> {
    test(|h| {
        h.hear("Start a local agent to list files");
        wait(h);
        let r = h.hear("Show task 1 context");
        assert!(r.text.contains("direct tool"), "{r:?}");
        h.data().jobs[0].direct = false;
        assert!(
            h.hear("Show token usage for task 1")
                .text
                .contains("no recorded")
        );
        assert_eq!(h.profile().jobs.len(), 1);
        Ok(())
    })
}

#[test]
fn spoken_pause_or_stop_during_review_never_selects_an_unrelated_worker() -> Result<()> {
    for (phrase, state) in [
        ("pause the task", Status::Paused),
        ("stop the agent", Status::Cancelled),
        ("cancel the task", Status::Cancelled),
    ] {
        test(|h| {
            h.hear("Start two local agents one to draft Mercury and one to draft Venus");
            h.apply_event(pending(2))?;
            let challenge = h.pending.as_ref().unwrap().words.clone();
            let answer = h.hear(phrase);
            assert_eq!(
                h.profile().jobs[0].status,
                Status::Running,
                "{phrase}: {answer:?}"
            );
            assert_eq!(h.profile().jobs[1].status, state);
            assert!(answer.text.contains("Task 2"), "{answer:?}");
            assert!(!h.has_pending());
            assert_eq!(h.hear(&challenge).card, Card::Error);
            assert!(!h.workspace.join("file-2.txt").exists());
            h.hard_stop();
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn spoken_resume_never_replays_a_completed_effect_or_guesses_between_stopped_agents() -> Result<()>
{
    test(|h| {
        h.hear("Start two local agents one to draft Mercury and one to draft Venus");
        h.hear("Pause task one");
        h.hear("Pause task two");
        let response = h.hear("Resume task");
        assert!(response.text.contains("Which task"), "{response:?}");
        assert!(!h.busy());
        assert_eq!(h.hear("Resume task two").card, Card::Task);
        let mut proposal = pending(2);
        if let Event::Propose { run, .. } = &mut proposal {
            *run = 2
        }
        h.apply_event(proposal)?;
        let words = h.pending.as_ref().unwrap().words.clone();
        h.hear(&words);
        let saved = h.profile().jobs[1].result.clone();
        assert_eq!(
            fs::read_to_string(h.workspace.join("file-2.txt"))?,
            "new file"
        );
        for input in ["Resume task two", "Retry agent two", "Continue task 2"] {
            let reply = h.hear(input);
            assert_eq!(reply.card, Card::Error, "{input}: {reply:?}");
            let job = &h.profile().jobs[1];
            assert_eq!(job.status, Status::Finished);
            assert_eq!(job.run, 2);
            assert_eq!(job.result, saved);
            assert!(!h.busy());
        }
        Ok(())
    })
}

#[test]
fn spoken_resume_after_review_refreshes_evidence_and_consumes_approval_once() -> Result<()> {
    test(|h| {
        let target = h.workspace.join("file-1.txt");
        h.hear("Start a local agent to draft Mercury");
        let preview = h.apply_event(pending(1))?.unwrap();
        let old = h.pending.as_ref().unwrap().words.clone();
        assert!(
            preview.text.contains("Create file-1.txt") && preview.text.contains("new file"),
            "{preview:?}"
        );
        h.hear("Pause task one");
        assert!(!target.try_exists()? && !h.has_pending());
        fs::write(&target, "changed while paused")?;
        assert_eq!(h.hear(&old).card, Card::Error);
        assert_eq!(h.hear("Resume task one").card, Card::Task);
        assert!(h.apply_event(pending(1))?.is_none());
        let second = h
            .apply_event(Event::Propose {
                id: 1,
                run: 2,
                trace: vec!["read file-1.txt".into()],
                tool: brain::Tool::Patch {
                    path: "file-1.txt".into(),
                    old: "changed while paused".into(),
                    new: "new file".into(),
                },
            })?
            .unwrap();
        assert!(
            second.text.contains("changed while paused")
                && second.text.contains("file-1.txt")
                && second.text.contains("new file"),
            "{second:?}"
        );
        let words = h.pending.as_ref().unwrap().words.clone();
        assert_ne!(old, words);
        assert_eq!(fs::read_to_string(&target)?, "changed while paused");
        h.hear(&words);
        assert_eq!(fs::read_to_string(&target)?, "new file");
        assert_eq!(h.hear(&words).card, Card::Error);
        assert_eq!(h.profile().jobs[0].status, Status::Finished);
        assert!(!h.busy());
        Ok(())
    })
}

#[test]
fn spoken_control_by_goal_requires_one_whole_phrase_not_a_result_or_substring() -> Result<()> {
    test(|h| {
        h.hear("Start two local agents one to describe Mercury and one to describe Venus");
        h.data().jobs[0].result = "Venus was mentioned in the report".into();
        for bad in [
            "Pause the agent working on Ven",
            "Pause the agent working on describe",
        ] {
            let reply = h.hear(bad);
            assert_eq!(reply.card, Card::Error, "{reply:?}");
            assert!(h.profile().jobs.iter().all(|j| j.status == Status::Running));
        }
        assert!(
            h.hear("Pause the agent working on Venus")
                .text
                .contains("Task 2")
        );
        assert_eq!(h.profile().jobs[0].status, Status::Running);
        assert_eq!(h.profile().jobs[1].status, Status::Paused);
        assert!(
            h.hear("Resume the task about Venus")
                .text
                .contains("task 2")
        );
        assert_eq!(h.profile().jobs[1].run, 2);
        h.hard_stop();
        Ok(())
    })
}

#[test]
fn unknown_file_durability_blocks_resume_after_reopening() -> Result<()> {
    let dir = fixture();
    let open = || Harness::open(&dir, dir.join("unused"), None, Desktop::new(Detached, true));
    let mut h = open()?;
    h.model = brain::Dispatcher::dormant();
    h.hear("Start an agent to draft Mercury");
    h.apply_event(pending(1))?;
    let target = h.workspace.join("file-1.txt");
    let words = h.pending.as_ref().unwrap().words.clone();
    crate::store::interrupt_sync(target.clone());
    let error = h.hear(&words);
    assert_eq!(error.card, Card::Error, "{error:?}");
    assert!(error.text.contains("Check the file"));
    assert_eq!(fs::read_to_string(&target)?, "new file");
    assert!(!h.store.requires_reopen());
    assert_eq!(h.profile().jobs[0].status, Status::Unconfirmed);
    drop(h);
    let mut h = open()?;
    for command in ["Resume task one", "Retry agent one", &words] {
        assert_eq!(h.hear(command).card, Card::Error);
        assert_eq!(h.profile().jobs[0].status, Status::Unconfirmed);
        assert_eq!(h.profile().jobs[0].run, 1);
        assert!(!h.busy() && !h.has_pending());
    }
    drop(h);
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn unknown_approval_checkpoint_cannot_authorize_the_write() -> Result<()> {
    let dir = fixture();
    let open = || Harness::open(&dir, dir.join("unused"), None, Desktop::new(Detached, true));
    let mut h = open()?;
    h.model = brain::Dispatcher::dormant();
    h.hear("Start an agent to draft Mercury");
    h.apply_event(pending(1))?;
    let target = h.workspace.join("file-1.txt");
    let words = h.pending.as_ref().unwrap().words.clone();
    crate::store::interrupt_sync(h.store.dir.join("profile.json"));
    let error = h.hear(&words);
    assert!(h.store.requires_reopen());
    assert_eq!(error.card, Card::Error);
    assert!(error.text.contains("Reopen BurnOS"), "{error:?}");
    assert!(!target.try_exists()? && !h.has_pending());
    for input in [
        &*words,
        "Start a local agent to list files",
        "Resume task one",
    ] {
        assert_eq!(h.hear(input).card, Card::Error);
        assert!(!target.try_exists()? && !h.has_pending() && !h.busy());
    }
    drop(h);
    let mut h = open()?;
    assert_eq!(h.profile().jobs[0].status, Status::Unconfirmed);
    assert_eq!(h.hear(&words).card, Card::Error);
    assert!(!target.try_exists()?);
    drop(h);
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn video_regressions_volume_clear_tasks_bare_start_and_bounded_task_speech() -> Result<()> {
    test(|h| {
        // 1. Natural volume commands ("Turn down the volume", etc.) adjust volume directly.
        let initial = h.profile().volume;
        for (phrase, delta) in [
            ("Turn down the volume.", -10i16),
            ("Could you lower the volume please?", -10),
            ("Turn up the volume.", 10),
            ("Raise the volume.", 10),
            ("Speak quieter.", -10),
            ("Speak louder.", 10),
        ] {
            let expected = (h.profile().volume as i16 + delta).clamp(0, 100) as u8;
            let r = h.hear(phrase);
            assert_eq!(r.card, Card::Volume, "{phrase}: {r:?}");
            assert_eq!(h.profile().volume, expected, "{phrase}");
        }
        assert_eq!(h.profile().volume, initial);
        assert!(h.profile().jobs.is_empty());

        // 2. Bare "Start a new task" asks for a goal instead of launching a broken agent job.
        for phrase in [
            "Start a new task.",
            "Create a new task.",
            "Start an agent.",
        ] {
            let r = h.hear(phrase);
            assert_eq!(r.card, Card::Task, "{phrase}: {r:?}");
            assert!(r.text.contains("What would you like"), "{phrase}: {r:?}");
            assert!(h.profile().jobs.is_empty(), "{phrase}");
        }

        // 3. Task list with >4 jobs never spams historical evidence into speech,
        //    only annotates the visible page in text, and clips speech on word boundaries.
        let mut chat = Job::new(1, Role::Talk, "Hello.");
        chat.status = Status::Finished;
        h.data().jobs.push(chat);
        h.data().history.push(Dialogue {
            request: "Hello.".into(),
            answer: "Hi!".into(),
            ..Default::default()
        });
        for id in 2..=10u64 {
            let mut job = Job::new(
                id,
                Role::Agent,
                "Why did this task fail? Use the reason in its output.",
            );
            job.status = Status::Finished;
            job.result = "The error indicates a missing Cargo.toml file in the specified directory, which is a common issue with the BurnOS environment.".into();
            h.data().jobs.push(job);
        }
        h.data().next_id = 11;

        for phrase in ["Show tasks.", "Show Tas.", "Show Tass."] {
            let r = h.hear(phrase);
            assert!(matches!(r.view, View::Tasks(_)), "{phrase}: {r:?}");
            assert!(
                !r.spoken.contains("evidence is"),
                "spoken task board must not dump evidence lines: {}",
                r.spoken
            );
            assert!(
                r.spoken.contains("Task 10, Finished. Why did this task fail?")
                    && !r.spoken.contains("Use the reas"),
                "spoken task goal must end cleanly on sentence/word boundary: {}",
                r.spoken
            );
            assert!(
                r.text.contains("Task 10 evidence is not verified.")
                    && !r.text.contains("Task 2 evidence is not verified."),
                "text should only annotate the visible page: {}",
                r.text
            );
        }

        // 4. Single-task summary of ~220 chars fits on one page without an orphan Page 2.
        let single = h.hear("Show task 10.");
        assert!(
            !matches!(single.view, View::Page { more: true, .. }),
            "short task summary should not split an orphan page 2: {single:?}"
        );

        // 5. "Clear all tasks" requires approval, clears task history, and keeps chat history.
        let review = h.hear("Clear all tasks.");
        assert_eq!(review.card, Card::Approval, "{review:?}");
        assert!(!matches!(review.view, View::Tasks(_)));
        let words = h.pending.as_ref().unwrap().words.clone();
        let cleared = h.hear(&words);
        assert_eq!(cleared.card, Card::Task, "{cleared:?}");
        assert!(cleared.text.contains("Task history cleared"), "{cleared:?}");
        assert_eq!(h.profile().history.len(), 1);
        assert!(h.profile().jobs.iter().all(|j| j.role == Role::Talk));
        assert_eq!(h.hear("Show tasks.").text, "There are no tasks yet.");
        Ok(())
    })
}
