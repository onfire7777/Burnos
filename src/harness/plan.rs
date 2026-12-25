//! One checklist per project. A row can describe a goal, but it cannot
//! execute. Starting a worker is a distinct, single-use spoken review.
use super::*;
use crate::platform::folders::Folder;
use crate::store::plan::{Item, Plan, Priority, Progress, Todo};

pub(super) const ROWS: usize = 4;
const ASK: &str = "Say show my plan, then use an item number.";
const CHANGED: &str = "That project plan changed. Say show my plan.";

#[derive(Debug, Clone)]
pub(super) enum Change {
    Put(Option<Item>, Item),
    Remove(Item),
    Work(Item),
    List(Option<Progress>),
}
#[derive(Debug, Clone)]
pub(super) struct Review {
    project: Option<Folder>,
    change: Change,
}

fn id(s: &str) -> Result<u64> {
    number(s.trim_start_matches("number "))
        .filter(|n| *n != 0)
        .ok_or_else(|| ASK.into())
}

fn input(goal: &str) -> Option<Todo> {
    let normalized = normal(goal)
        .replacen("plan: ", "plan ", 1)
        .replacen("list: ", "list ", 1);
    let line = commands::polite(&normalized);
    if matches!(
        line,
        "show my plan"
            | "show the project plan"
            | "show my list"
            | "show my to do list"
            | "show my todo list"
            | "show my to-do list"
            | "list my todos"
            | "read my plan"
            | "show plan"
            | "show project plan"
            | "show my reminders"
            | "show reminders"
            | "list my reminders"
            | "list reminders"
    ) {
        return Some(Todo::List { status: None });
    }
    for (prefix, priority) in [
        ("add a high priority item to my plan ", Priority::High),
        ("add a low priority item to my plan ", Priority::Low),
        ("add to my plan ", Priority::Medium),
        ("add to the plan ", Priority::Medium),
        ("add to my todo list ", Priority::Medium),
        ("add to my to do list ", Priority::Medium),
        ("add to my to-do list ", Priority::Medium),
        ("add to my list ", Priority::Medium),
        ("add plan item ", Priority::Medium),
        ("add a to do ", Priority::Medium),
        ("add a todo ", Priority::Medium),
        ("remind me to ", Priority::Medium),
        ("make a reminder to ", Priority::Medium),
        ("make a reminder for ", Priority::Medium),
        ("set a reminder to ", Priority::Medium),
        ("set a reminder for ", Priority::Medium),
        ("create a reminder to ", Priority::Medium),
        ("create a reminder for ", Priority::Medium),
        ("add a reminder to ", Priority::Medium),
        ("add a reminder for ", Priority::Medium),
        ("add reminder to ", Priority::Medium),
        ("add reminder for ", Priority::Medium),
    ] {
        if let Some(s) = line.strip_prefix(prefix) {
            let s = s.trim_start_matches(": ");
            let title = recall::spoken_tail(goal, s)
                .trim_end_matches(['.', '!'])
                .trim()
                .to_owned();
            if title.is_empty() {
                return None;
            }
            return Some(Todo::Create {
                title,
                description: None,
                priority,
            });
        }
    }
    let (status, verb) = if let Some(rest) = suffix(
        line,
        &["complete item ", "complete plan item ", "finish item "],
    ) {
        (Progress::Completed, rest)
    } else if let Some(rest) = suffix(line, &["reopen item ", "reopen plan item "]) {
        (Progress::Pending, rest)
    } else {
        let rest = suffix(line, &["mark item ", "mark plan item "])?;
        let (rest, status) = [
            "in progress",
            "as done",
            "as complete",
            "as completed",
            "done",
            "complete",
            "completed",
            "pending",
        ]
        .into_iter()
        .find_map(|s| rest.strip_suffix(&format!(" {s}")).map(|r| (r, s)))?;
        let status = match status {
            "pending" => Progress::Pending,
            "in progress" => Progress::InProgress,
            _ => Progress::Completed,
        };
        (status, rest.trim_end_matches(" as"))
    };
    Some(Todo::Update {
        id: id(verb).ok()?.to_string(),
        title: None,
        description: None,
        status: Some(status),
        priority: None,
    })
}
pub(super) fn direct_agent(goal: &str) -> Option<brain::Tool> {
    if !brain::needs_tools(&Role::Agent, goal) {
        return None;
    }
    input(goal).map(brain::Tool::Todo)
}
fn valid(text: &str, max: usize) -> bool {
    text.trim() == text
        && text.len() <= max
        && !text.chars().any(char::is_control)
        && !sensitive(text)
}
fn checked(row: &Item) -> Result<()> {
    if row.title.is_empty() || !valid(&row.title, 240) || !valid(&row.description, 600) {
        return Err("Use a short plan item without credentials or control characters.".into());
    }
    Ok(())
}
fn details(row: &Item) -> String {
    let extra = if row.description.is_empty() {
        String::new()
    } else {
        format!("\n{}", row.description)
    };
    let job = row
        .job
        .map(|id| format!(" · Task {id}"))
        .unwrap_or_default();
    format!(
        "Item {} · {} · {} priority{job}\n{}{extra}",
        row.id,
        row.status.label(),
        row.priority.label(),
        row.title
    )
}
impl Harness {
    fn plan(&self) -> &Plan {
        &self.profile().projects.plan
    }
    fn todo_change(&self, todo: Todo) -> Result<Change> {
        Ok(match todo {
            Todo::List { status } => Change::List(status),
            Todo::Create {
                title,
                description,
                priority,
            } => {
                let item = Item {
                    id: self.plan().next_id()?,
                    title,
                    description: description.unwrap_or_default(),
                    priority,
                    status: Progress::Pending,
                    job: None,
                };
                checked(&item)?;
                if self.plan().items.iter().any(|i| {
                    normal(&i.title) == normal(&item.title) && i.status != Progress::Completed
                }) {
                    return Err("That item is already in your plan.".into());
                }
                Change::Put(None, item)
            }
            Todo::Update {
                id: key,
                title,
                description,
                status,
                priority,
            } => {
                let prior = self.plan().item(id(&key)?)?.clone();
                let mut item = prior.clone();
                if let Some(title) = title {
                    item.title = title;
                }
                if let Some(description) = description {
                    item.description = description;
                }
                if let Some(status) = status {
                    item.status = status;
                }
                if let Some(priority) = priority {
                    item.priority = priority;
                }
                checked(&item)?;
                if prior == item {
                    return Err("That plan item already matches.".into());
                }
                Change::Put(Some(prior), item)
            }
        })
    }
    fn plan_review(&self, change: Change) -> (Action, String) {
        let summary = match &change {
            Change::Put(None, item) => format!("Add this to the plan?\n{}", details(item)),
            Change::Put(Some(old), item) => {
                format!("Update item {} “{}”?\n{}", old.id, old.title, details(item))
            }
            Change::Remove(item) => format!(
                "Remove item {} from the plan? Linked jobs stay in task history.\n{}",
                item.id, item.title
            ),
            Change::Work(item) => format!(
                "Start a local agent for item {}?\n{}\nActions require separate approval.",
                item.id, item.title
            ),
            Change::List(_) => "Show the project plan locally?".into(),
        };
        let review = Review {
            change,
            project: self.profile().projects.active.clone(),
        };
        (Action::Plan(Box::new(review)), self.in_project(summary))
    }
    pub(super) fn propose_todo(&self, todo: Todo) -> Result<(Action, String)> {
        Ok(self.plan_review(self.todo_change(todo)?))
    }
    fn save_plan(&mut self, plan: Plan) -> Result<()> {
        let old = std::mem::replace(&mut self.data().projects.plan, plan);
        if let Err(e) = self.store.save() {
            self.data().projects.plan = old;
            return Err(e);
        }
        Ok(())
    }
    pub(super) fn apply_plan(&mut self, review: Review) -> Result<Reply> {
        if self.profile().projects.active != review.project {
            return Err(CHANGED.into());
        }
        self.projects.check()?;
        let mut plan = self.plan().clone();
        match review.change {
            Change::List(filter) => self.plan_page(filter, 0),
            Change::Put(before, item) => {
                if plan.item(item.id).ok() != before.as_ref() {
                    return Err(CHANGED.into());
                }
                checked(&item)?;
                let id = item.id;
                let action = if before.is_some() { "Updated" } else { "Added" };
                let title = item.title.clone();
                let state = item.status;
                plan.put(item)?;
                self.save_plan(plan)?;
                let index = self
                    .plan()
                    .ordered(None)
                    .iter()
                    .position(|i| i.id == id)
                    .ok_or(CHANGED)?;
                let mut r = self.plan_page(None, index / ROWS * ROWS)?;
                r.spoken = format!(
                    "{action} item {id}. {}. {}.",
                    clip(&title, 96),
                    state.label()
                );
                Ok(r)
            }
            Change::Remove(item) => {
                if plan.item(item.id)? != &item {
                    return Err(CHANGED.into());
                }
                plan.remove(item.id)?;
                self.save_plan(plan)?;
                Ok(Reply::new(Card::Task, format!("Removed item {}.", item.id)))
            }
            Change::Work(mut item) => {
                if plan.item(item.id)? != &item {
                    return Err(CHANGED.into());
                }
                if item.status == Progress::Completed {
                    return Err("Reopen that plan item first.".into());
                }
                if let Some(id) = item.job
                    && let Ok(job) = self.select(Some(id), false)
                    && matches!(
                        job.status,
                        Status::Running
                            | Status::Waiting
                            | Status::Review
                            | Status::Applying
                            | Status::Paused
                            | Status::Unconfirmed
                    )
                {
                    return Err(format!(
                        "Item {} already has task {id}. Say review task {id}.",
                        item.id
                    )
                    .into());
                }
                checked(&item)?;
                let task = self.profile().next_id;
                let reply = self.new_job(&item.title, Role::Agent, None, String::new())?;
                item.job = Some(task);
                item.status = Progress::InProgress;
                plan.put(item)?;
                self.save_plan(plan)?;
                Ok(reply)
            }
        }
    }
    pub(super) fn plan_page(&self, filter: Option<Progress>, offset: usize) -> Result<Reply> {
        let plan = self.plan();
        let rows = plan.ordered(filter);
        if rows.is_empty() {
            let msg = if filter.is_some() {
                "There are no matching items. Say show my plan."
            } else {
                "Your project plan is empty. Say add to my plan and the first step."
            };
            return Ok(Reply::new(Card::Task, msg));
        }
        if offset >= rows.len() {
            return Err("That's the end of this plan.".into());
        }
        let total = rows.len();
        let title = match filter {
            None => "Project plan",
            Some(Progress::InProgress) => "In progress",
            Some(Progress::Completed) => "Completed items",
            Some(Progress::Pending) => "Pending items",
        };
        let rows = rows
            .into_iter()
            .skip(offset)
            .take(ROWS)
            .map(|i| {
                let linked = i.job.and_then(|id| self.select(Some(id), false).ok());
                let label = if i.status == Progress::Completed {
                    "Completed".into()
                } else if let Some(j) = linked {
                    format!("Task {} · {}", j.id, Self::job_state(j))
                } else {
                    i.status.label().into()
                };
                let status = match i.status {
                    Progress::Completed => Status::Finished,
                    Progress::InProgress => Status::Running,
                    Progress::Pending => Status::Paused,
                };
                TaskRow {
                    id: i.id,
                    parent: None,
                    goal: i.title.clone(),
                    state: label,
                    role: i.priority.label(),
                    status,
                }
            })
            .collect::<Vec<_>>();
        let words = rows
            .iter()
            .map(|r| format!("{}. {}. {}.", r.id, clip(&r.goal, 46), clip(&r.state, 28)))
            .collect::<Vec<_>>()
            .join(" ");
        let mut r = Reply::new(Card::Task, format!("{title}. {words}"));
        r.view = View::Plan {
            page: TaskPage {
                first: offset + 1,
                title,
                total,
                rows,
            },
            filter,
        };
        Ok(r)
    }

    pub(super) fn plan_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        let change = if let Some(todo) = input(line) {
            let mut change = self.todo_change(todo)?;
            if let Change::Put(None, item) = &mut change {
                item.title = recall::spoken_tail(raw, &normal(&item.title))
                    .trim_end_matches(['.', '!'])
                    .trim()
                    .to_owned();
                checked(item)?;
            }
            change
        } else if let Some((_, status)) = [
            ("show completed items", Progress::Completed),
            ("show pending items", Progress::Pending),
            ("show items in progress", Progress::InProgress),
            ("show open items", Progress::Pending),
        ]
        .into_iter()
        .find(|(p, _)| line == *p)
        {
            Change::List(Some(status))
        } else if matches!(
            line,
            "next plan items" | "more plan items" | "previous plan items"
        ) {
            if !self.plan_readback() {
                return self.plan_page(None, 0).map(Some);
            }
            return self.navigate(if line.starts_with("previous") {
                "previous page"
            } else {
                "next page"
            });
        } else if let Some(n) = suffix(
            line,
            &[
                "read result for item ",
                "read the result for item ",
                "read item result ",
            ],
        ) {
            let task = self
                .plan()
                .item(id(n)?)?
                .job
                .ok_or("That item has no linked task.")?;
            return self.task_action(task, "read").map(Some);
        } else if let Some(n) = suffix(
            line,
            &[
                "read plan item ",
                "show plan item ",
                "read item ",
                "show item ",
            ],
        ) {
            return Ok(Some(Reply::new(
                Card::Task,
                details(self.plan().item(id(n)?)?),
            )));
        } else if let Some(n) = suffix(
            line,
            &["remove plan item ", "delete plan item ", "remove item "],
        ) {
            Change::Remove(self.plan().item(id(n)?)?.clone())
        } else if let Some(n) = suffix(
            line,
            &[
                "work on plan item ",
                "work on item ",
                "start item ",
                "start plan item ",
            ],
        ) {
            Change::Work(self.plan().item(id(n)?)?.clone())
        } else if matches!(
            line,
            "work on the next item"
                | "work on my next item"
                | "start next plan item"
                | "start the next plan item"
        ) {
            let next = self
                .plan()
                .ordered(Some(Progress::Pending))
                .first()
                .copied()
                .ok_or("There are no pending items.")?;
            Change::Work(next.clone())
        } else if let Some(rest) = suffix(
            line,
            &[
                "rename item ",
                "rename plan item ",
                "describe item ",
                "set description for item ",
            ],
        ) {
            let (n, new) = rest
                .split_once(" to ")
                .ok_or("Say rename item one to, followed by the new title.")?;
            let value = recall::spoken_tail(raw, new)
                .trim_end_matches(['.', '!'])
                .to_owned();
            let rename = line.starts_with("rename");
            self.todo_change(Todo::Update {
                id: id(n)?.to_string(),
                title: rename.then(|| value.clone()),
                description: (!rename).then_some(value),
                status: None,
                priority: None,
            })?
        } else if let Some(rest) = suffix(line, &["make item ", "set item "])
            && let Some(tail) = rest.strip_suffix(" priority")
        {
            let (n, value) = tail.rsplit_once(' ').ok_or(ASK)?;
            let priority = match value {
                "high" => Priority::High,
                "low" => Priority::Low,
                "medium" => Priority::Medium,
                _ => return Err("Use high, medium or low priority.".into()),
            };
            self.todo_change(Todo::Update {
                id: id(n.trim_end_matches(" to"))?.to_string(),
                title: None,
                description: None,
                status: None,
                priority: Some(priority),
            })?
        } else {
            return Ok(None);
        };
        self.stop_chat()?;
        if matches!(change, Change::Work(_) | Change::Remove(_)) {
            let (action, summary) = self.plan_review(change);
            Ok(Some(self.review(action, summary)))
        } else {
            self.apply_plan(Review {
                change,
                project: self.profile().projects.active.clone(),
            })
            .map(Some)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};
    fn open(root: &Path) -> Result<Harness> {
        Harness::open(
            root,
            root.join("absent"),
            None,
            Desktop::new(Detached, false),
        )
    }
    fn approve(h: &mut Harness) -> Reply {
        let words = h.pending.as_ref().unwrap().words.clone();
        h.hear(&words)
    }
    fn page(r: &Reply) -> &TaskPage {
        let View::Plan { page, .. } = &r.view else {
            panic!("Expected plan {r:?}")
        };
        page
    }
    #[test]
    fn project_checklist_is_voice_operable_without_a_model() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = open(&dir)?;
        assert!(h.hear("show my plan").text.contains("empty"));
        assert_eq!(
            page(&h.hear("Add to my plan: Read the PDF.")).rows[0].goal,
            "Read the PDF"
        );
        h.hear("Add to my plan count files");
        h.hear("Make item two high priority.");
        assert_eq!(page(&h.hear("show my to do list")).rows[0].id, 2);
        h.hear("Rename item one to Compare the API.");
        h.hear("Set description for item one to Check the README.");
        let r = h.hear("Read item one.");
        assert!(
            r.text.contains("Compare the API") && r.text.contains("Check the README"),
            "{r:?}"
        );
        assert_eq!(h.hear("Work on the next item.").card, Card::Approval);
        assert!(h.profile().jobs.is_empty());
        assert!(approve(&mut h).text.contains("task 1"));
        let deadline = Instant::now() + Duration::from_secs(3);
        while h.busy() {
            h.poll();
            assert!(Instant::now() < deadline);
        }
        assert_eq!(h.plan().item(2)?.status, Progress::InProgress);
        assert_eq!(h.plan().item(2)?.job, Some(1));
        assert!(
            h.hear("Read result for item two.")
                .text
                .contains("visible file")
        );
        h.hear("Mark item two as done.");
        assert_eq!(page(&h.hear("Show completed items")).rows[0].id, 2);
        drop(h);
        let mut h = open(&dir)?;
        assert_eq!(h.plan().item(2)?.status, Progress::Completed);
        assert_eq!(h.plan().item(2)?.job, Some(1));
        h.hear("Reopen item two.");
        assert_eq!(h.plan().item(2)?.status, Progress::Pending);
        h.hear("Remove item two.");
        h.hear("cancel");
        assert_eq!(h.plan().items.len(), 2);
        h.hear("remove item two");
        approve(&mut h);
        h.hear("Add to my plan Review the notes");
        assert_eq!(h.plan().items[1].id, 3);
        assert!(h.profile().history.is_empty());
        Ok(())
    }

    #[test]
    fn plan_pagination_and_stale_approval_do_not_retarget_items() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = open(&dir)?;
        for i in 1..=10 {
            h.hear(&format!("Add to my plan review file {i}"));
        }
        assert_eq!(page(&h.hear("show my plan")).first, 1);
        assert_eq!(page(&h.hear("next page")).first, 5);
        assert_eq!(page(&h.hear("read more")).first, 9);
        assert_eq!(page(&h.hear("previous plan items")).first, 5);
        h.hear("remove item two");
        h.data().projects.plan.items[1].title = "A different item".into();
        assert_eq!(approve(&mut h).card, Card::Error);
        assert_eq!(h.plan().items.len(), 10);
        h.hear("Add to my plan my password is synthetic.");
        assert_eq!(h.plan().items.len(), 10);
        Ok(())
    }

    #[test]
    fn reformed_todo_tool_proposes_only_one_change() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = open(&dir)?;
        let call = brain::Tool::parse(
            r#"{"name":"todo","arguments":{"action":"create","title":"Check storage","description":"Use sample data","priority":"high"}}"#,
        )?;
        let (action, summary) = h.propose_tool(call, false)?;
        assert!(summary.contains("Check storage") && summary.contains("Use sample data"));
        h.review(action, summary);
        assert!(h.plan().items.is_empty());
        approve(&mut h);
        assert_eq!(h.plan().item(1)?.priority, Priority::High);
        let _ = h.hear("Start a local agent to complete item one");
        assert_eq!(h.poll().unwrap().card, Card::Approval);
        assert_eq!(h.plan().item(1)?.status, Progress::Pending);
        approve(&mut h);
        assert_eq!(h.plan().item(1)?.status, Progress::Completed);
        assert!(!h.profile().jobs[0].result.contains("Check storage"));
        for bad in [
            r#"{"tool":"todo","action":"update","id":"1","status":"finished"}"#,
            r#"{"tool":"todo","action":"create","title":"Clean","run":true}"#,
            r#"{"tool":"todo","action":"complete","id":"1"}"#,
        ] {
            assert!(brain::Tool::parse(bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn natural_reminder_phrases_create_and_list_plan_items() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = open(&dir)?;
        let r1 = h.hear("Make a reminder to call mom at 5");
        assert_eq!(r1.card, Card::Task, "{r1:?}");
        assert_eq!(page(&r1).rows[0].goal, "call mom at 5");
        let r2 = h.hear("Remind me to buy milk tomorrow.");
        assert_eq!(r2.card, Card::Task, "{r2:?}");
        assert!(h.plan().items.iter().any(|i| i.title == "buy milk tomorrow"));
        let list = h.hear("Show my reminders");
        assert!(list.text.contains("call mom at 5") && list.text.contains("buy milk tomorrow"));
        assert!(input("remind me what did you say about mars").is_none());
        Ok(())
    }
}
