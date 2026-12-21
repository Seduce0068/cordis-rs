//! Stub port of the upstream `tool-todo` plugin.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cordis_rs::{Context, Disposer, Fiber, Lifecycle, Plugin};

const DESCRIPTION_HEAD: &str = "Record and update a task list to plan multi-step work and show progress; skip it for trivial single-step tasks. Add one todo per concrete step before you start. ";
const DESCRIPTION_PARALLEL: &str = "While work remains, keep the todos being worked on `in_progress`, several only when work runs in parallel. ";
const DESCRIPTION_SINGLE: &str = "While work remains, keep exactly one todo `in_progress`. ";
const DESCRIPTION_TAIL: &str = "Mark each todo `completed` as soon as it is done.";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn describe(allow_parallel: bool) -> String {
    let clause = if allow_parallel {
        DESCRIPTION_PARALLEL
    } else {
        DESCRIPTION_SINGLE
    };
    format!("{DESCRIPTION_HEAD}{clause}{DESCRIPTION_TAIL}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TodoItem {
    content: String,
    status: TodoStatus,
}

impl TodoItem {
    fn new(content: &str, status: TodoStatus) -> Self {
        Self {
            content: content.to_string(),
            status,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Counts {
    pending: usize,
    in_progress: usize,
    completed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TodoWriteResult {
    todos: Vec<TodoItem>,
    counts: Counts,
}

impl TodoWriteResult {
    fn render(&self) -> String {
        format!(
            "Updated todo list: {} pending, {} in progress, {} completed.",
            self.counts.pending, self.counts.in_progress, self.counts.completed
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolFailure {
    /// Upstream `ToolArgsError`.
    Args(String),
    /// Upstream `ToolContextUnavailableError`.
    ContextUnavailable(String),
    /// Test harness only: no tool with that name was registered.
    NotFound(String),
}

#[derive(Debug, Clone)]
struct RawTodo {
    content: String,
    status: String,
}

impl RawTodo {
    fn new(content: &str, status: &str) -> Self {
        Self {
            content: content.to_string(),
            status: status.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
struct TodoWriteArgs {
    todos: Vec<RawTodo>,
}

#[derive(Debug, Clone)]
struct ToolExecution {
    agent: Option<String>,
}

impl ToolExecution {
    fn agent(name: &str) -> Self {
        Self {
            agent: Some(name.to_string()),
        }
    }

    fn anonymous() -> Self {
        Self { agent: None }
    }
}

/// Port of `toTodoList`: trimmed non-empty unique content, a valid status,
/// and at most one `in_progress` item unless parallel work is allowed.
fn to_todo_list(raw: &[RawTodo], allow_parallel: bool) -> Result<Vec<TodoItem>, ToolFailure> {
    let mut todos = Vec::with_capacity(raw.len());
    let mut seen = HashSet::new();
    let mut active = 0usize;
    for (index, item) in raw.iter().enumerate() {
        let content = item.content.trim().to_string();
        if content.is_empty() {
            return Err(ToolFailure::Args(format!(
                "todos[{index}].content must be a non-empty string"
            )));
        }
        if seen.contains(&content) {
            return Err(ToolFailure::Args(format!(
                "todos[{index}].content duplicates {content:?}"
            )));
        }
        seen.insert(content.clone());
        let status = TodoStatus::parse(&item.status).ok_or_else(|| {
            ToolFailure::Args(format!(
                "todos[{index}].status must be one of pending, in_progress, completed"
            ))
        })?;
        if status == TodoStatus::InProgress {
            active += 1;
        }
        todos.push(TodoItem { content, status });
    }
    if !allow_parallel && active > 1 {
        return Err(ToolFailure::Args(format!(
            "at most one task may be in_progress (got {active})"
        )));
    }
    Ok(todos)
}

// --- tools and session projection service stubs ----------------------------

type ToolHandler = Arc<
    dyn Fn(TodoWriteArgs, ToolExecution) -> BoxFuture<'static, Result<TodoWriteResult, ToolFailure>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct ToolDefinition {
    id: u64,
    name: String,
    description: String,
    handler: ToolHandler,
}

#[derive(Default)]
struct ToolsState {
    next_id: u64,
    entries: Vec<ToolDefinition>,
}

#[derive(Default, Clone)]
struct Tools {
    state: Arc<Mutex<ToolsState>>,
}

impl Tools {
    fn register(&self, mut definition: ToolDefinition) -> Disposer {
        let state = self.state.clone();
        let mut guard = state.lock().expect("tools poisoned");
        definition.id = guard.next_id;
        guard.next_id += 1;
        let id = definition.id;
        guard.entries.push(definition);
        drop(guard);

        Disposer::new(move || {
            let state = state.clone();
            async move {
                state
                    .lock()
                    .expect("tools poisoned")
                    .entries
                    .retain(|entry| entry.id != id);
                Ok(())
            }
        })
    }

    fn names(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("tools poisoned")
            .entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    fn description(&self, name: &str) -> Option<String> {
        self.state
            .lock()
            .expect("tools poisoned")
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.description.clone())
    }

    async fn invoke(
        &self,
        name: &str,
        args: TodoWriteArgs,
        exec: ToolExecution,
    ) -> Result<TodoWriteResult, ToolFailure> {
        let handler = {
            let guard = self.state.lock().expect("tools poisoned");
            guard
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| entry.handler.clone())
        };
        match handler {
            Some(handler) => handler(args, exec).await,
            None => Err(ToolFailure::NotFound(name.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionEvent {
    TodoWrite { todos: Vec<TodoItem> },
    TurnStart,
}

#[derive(Default, Clone)]
struct SessionProjections {
    registered: Arc<Mutex<Vec<String>>>,
    todos: Arc<Mutex<Option<Vec<TodoItem>>>>,
}

impl SessionProjections {
    fn register(&self, key: &str) -> Disposer {
        let registered = self.registered.clone();
        registered
            .lock()
            .expect("projections poisoned")
            .push(key.to_string());
        let key = key.to_string();
        Disposer::new(move || {
            let registered = registered.clone();
            async move {
                registered
                    .lock()
                    .expect("projections poisoned")
                    .retain(|current| current != &key);
                Ok(())
            }
        })
    }

    fn is_registered(&self, key: &str) -> bool {
        self.registered
            .lock()
            .expect("projections poisoned")
            .iter()
            .any(|current| current == key)
    }

    fn append(&self, event: SessionEvent) {
        let mut guard = self.todos.lock().expect("projection state poisoned");
        match event {
            SessionEvent::TodoWrite { todos } => *guard = Some(todos),
            SessionEvent::TurnStart => *guard = None,
        }
    }

    fn todos_view(&self) -> Option<Vec<TodoItem>> {
        self.todos
            .lock()
            .expect("projection state poisoned")
            .clone()
    }
}

/// Port of the tool's `execute`: validate, require an owning agent session,
/// append the whole-list `todo/write` event, and return canonical counts.
fn execute_todo_write(
    args: TodoWriteArgs,
    exec: &ToolExecution,
    allow_parallel: bool,
    projections: &SessionProjections,
) -> Result<TodoWriteResult, ToolFailure> {
    let todos = to_todo_list(&args.todos, allow_parallel)?;
    if exec.agent.is_none() {
        return Err(ToolFailure::ContextUnavailable(
            "todo_write requires an owning agent session".to_string(),
        ));
    }
    projections.append(SessionEvent::TodoWrite {
        todos: todos.clone(),
    });
    let count = |status: TodoStatus| todos.iter().filter(|todo| todo.status == status).count();
    let counts = Counts {
        pending: count(TodoStatus::Pending),
        in_progress: count(TodoStatus::InProgress),
        completed: count(TodoStatus::Completed),
    };
    Ok(TodoWriteResult { todos, counts })
}

// --- plugin ----------------------------------------------------------------

struct ToolTodo {
    allow_parallel: bool,
}

#[async_trait]
impl Plugin for ToolTodo {
    fn name(&self) -> &str {
        "tool-todo"
    }

    fn inject(&self) -> &[&str] {
        &["tools", "sessionProjections"]
    }

    async fn apply(&self, ctx: &Context) -> cordis_rs::Result<()> {
        let tools = ctx.require::<Tools>("tools").await?;
        let projections = ctx
            .require::<SessionProjections>("sessionProjections")
            .await?;
        let allow_parallel = self.allow_parallel;
        let tools_for_effect = tools.clone();
        let projections_for_effect = projections.clone();

        ctx.effect(move |scope| {
            let tools = tools_for_effect.clone();
            let projections = projections_for_effect.clone();
            async move {
                let projection_disposer = projections.register("todos");
                scope.on_dispose(move || async move { projection_disposer.dispose().await });

                let projections_for_handler = projections.clone();
                let handler: ToolHandler = Arc::new(move |args, exec| {
                    let projections = projections_for_handler.clone();
                    Box::pin(async move {
                        execute_todo_write(args, &exec, allow_parallel, &projections)
                    })
                });
                let tool_disposer = tools.register(ToolDefinition {
                    id: 0,
                    name: "todo_write".to_string(),
                    description: describe(allow_parallel),
                    handler,
                });
                scope.on_dispose(move || async move { tool_disposer.dispose().await });
                Ok(())
            }
        })
        .await
    }
}

// --- tests -----------------------------------------------------------------

#[tokio::test]
async fn tool_todo_waits_for_inject_registers_and_executes() {
    let ctx = Context::root("tool-todo-port");
    let tools = Tools::default();
    let projections = SessionProjections::default();
    let fiber = Fiber::mount(
        &ctx,
        Box::new(ToolTodo {
            allow_parallel: false,
        }),
    )
    .await
    .unwrap();

    assert_eq!(fiber.state(), Lifecycle::Pending);
    assert!(tools.names().is_empty());
    assert!(!projections.is_registered("todos"));

    ctx.provide("tools", tools.clone()).await.unwrap();
    fiber.refresh().await.unwrap();
    assert_eq!(fiber.state(), Lifecycle::Pending);
    assert!(tools.names().is_empty());
    assert!(!projections.is_registered("todos"));

    ctx.provide("sessionProjections", projections.clone())
        .await
        .unwrap();
    fiber.refresh().await.unwrap();
    assert_eq!(fiber.state(), Lifecycle::Active);
    assert_eq!(tools.names(), vec!["todo_write".to_string()]);
    assert!(projections.is_registered("todos"));
    assert!(
        tools
            .description("todo_write")
            .unwrap()
            .contains("keep exactly one todo `in_progress`")
    );

    let args = TodoWriteArgs {
        todos: vec![
            RawTodo::new(" investigate ", "completed"),
            RawTodo::new("implement", "in_progress"),
            RawTodo::new("verify", "pending"),
        ],
    };
    let result = tools
        .invoke("todo_write", args, ToolExecution::agent("alice"))
        .await
        .unwrap();
    assert_eq!(
        result.render(),
        "Updated todo list: 1 pending, 1 in progress, 1 completed."
    );
    assert_eq!(
        result.todos,
        vec![
            TodoItem::new("investigate", TodoStatus::Completed),
            TodoItem::new("implement", TodoStatus::InProgress),
            TodoItem::new("verify", TodoStatus::Pending),
        ]
    );
    assert_eq!(projections.todos_view(), Some(result.todos.clone()));

    // The projection reset on a new turn is part of the upstream fold.
    projections.append(SessionEvent::TurnStart);
    assert_eq!(projections.todos_view(), None);

    assert_eq!(
        tools
            .invoke(
                "todo_write",
                TodoWriteArgs { todos: vec![] },
                ToolExecution::anonymous()
            )
            .await,
        Err(ToolFailure::ContextUnavailable(
            "todo_write requires an owning agent session".to_string()
        ))
    );
    assert_eq!(
        tools
            .invoke(
                "missing_tool",
                TodoWriteArgs { todos: vec![] },
                ToolExecution::agent("alice")
            )
            .await,
        Err(ToolFailure::NotFound("missing_tool".to_string()))
    );

    // Losing one injection unloads the fiber and removes both registrations.
    ctx.remove_service("sessionProjections").unwrap();
    fiber.refresh().await.unwrap();
    assert_eq!(fiber.state(), Lifecycle::Pending);
    assert!(tools.names().is_empty());
    assert!(!projections.is_registered("todos"));
}

#[tokio::test]
async fn tool_todo_validates_status_duplicates_and_single_active_policy() {
    let ctx = Context::root("tool-todo-validation");
    let tools = Tools::default();
    let projections = SessionProjections::default();
    ctx.provide("tools", tools.clone()).await.unwrap();
    ctx.provide("sessionProjections", projections.clone())
        .await
        .unwrap();
    let fiber = Fiber::mount(
        &ctx,
        Box::new(ToolTodo {
            allow_parallel: false,
        }),
    )
    .await
    .unwrap();
    assert_eq!(fiber.state(), Lifecycle::Active);

    let invoke = |todos: Vec<RawTodo>| {
        let tools = tools.clone();
        async move {
            tools
                .invoke(
                    "todo_write",
                    TodoWriteArgs { todos },
                    ToolExecution::agent("alice"),
                )
                .await
        }
    };

    assert_eq!(
        invoke(vec![RawTodo::new("   ", "pending")]).await,
        Err(ToolFailure::Args(
            "todos[0].content must be a non-empty string".to_string()
        ))
    );
    assert_eq!(
        invoke(vec![
            RawTodo::new("same", "pending"),
            RawTodo::new(" same ", "completed"),
        ])
        .await,
        Err(ToolFailure::Args(
            "todos[1].content duplicates \"same\"".to_string()
        ))
    );
    assert_eq!(
        invoke(vec![RawTodo::new("task", "in progess")]).await,
        Err(ToolFailure::Args(
            "todos[0].status must be one of pending, in_progress, completed".to_string()
        ))
    );
    assert_eq!(
        invoke(vec![
            RawTodo::new("first", "in_progress"),
            RawTodo::new("second", "in_progress"),
        ])
        .await,
        Err(ToolFailure::Args(
            "at most one task may be in_progress (got 2)".to_string()
        ))
    );
    assert!(projections.todos_view().is_none());

    let ok = invoke(vec![
        RawTodo::new("first", "in_progress"),
        RawTodo::new("second", "pending"),
    ])
    .await
    .unwrap();
    assert_eq!(
        ok.counts,
        Counts {
            pending: 1,
            in_progress: 1,
            completed: 0,
        }
    );
    assert!(projections.todos_view().is_some());
}

#[tokio::test]
async fn tool_todo_allows_parallel_in_progress_when_configured() {
    let ctx = Context::root("tool-todo-parallel");
    let tools = Tools::default();
    let projections = SessionProjections::default();
    ctx.provide("tools", tools.clone()).await.unwrap();
    ctx.provide("sessionProjections", projections.clone())
        .await
        .unwrap();
    let fiber = Fiber::mount(
        &ctx,
        Box::new(ToolTodo {
            allow_parallel: true,
        }),
    )
    .await
    .unwrap();
    assert_eq!(fiber.state(), Lifecycle::Active);
    assert!(
        tools
            .description("todo_write")
            .unwrap()
            .contains("several only when work runs in parallel")
    );

    let result = tools
        .invoke(
            "todo_write",
            TodoWriteArgs {
                todos: vec![
                    RawTodo::new("a", "in_progress"),
                    RawTodo::new("b", "in_progress"),
                    RawTodo::new("c", "completed"),
                ],
            },
            ToolExecution::agent("alice"),
        )
        .await
        .unwrap();
    assert_eq!(
        result.render(),
        "Updated todo list: 0 pending, 2 in progress, 1 completed."
    );
    assert_eq!(projections.todos_view(), Some(result.todos));
}
