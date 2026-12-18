use crossbeam::channel::Sender;
use git2::{
    ApplyOptions, BranchType, Commit, Index, IndexAddOption, MergeAnalysis, Oid, PackBuilderStage,
    PushOptions, RemoteCallbacks, Repository, Sort, Status, StatusOptions,
};
use grep::{
    regex::RegexMatcher,
    searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink},
};
use lsp_server::{Message, RequestId, Response};
use lsp_types::{
    ApplyWorkspaceEditParams, CodeActionOrCommand, CodeActionParams, CodeActionResponse, Command,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    GotoDefinitionParams, GotoDefinitionResponse, HoverParams, InlayHint, InlayHintParams,
    Location, Position, Range, SemanticToken, SemanticTokens, SemanticTokensParams,
    SemanticTokensResult, ShowDocumentParams, TextDocumentPositionParams, TextEdit, Uri,
    WorkspaceEdit,
    request::{
        ApplyWorkspaceEdit, InlayHintRefreshRequest, Request, SemanticTokensRefresh, ShowDocument,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::to_value;
use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    io::{self},
    path::{Path, PathBuf},
    process,
    thread::spawn,
};

use crate::{
    app::{self, App, GitPush, HunkFilter, HunkId, MaAction, Office, SemanticTokenList},
    lsp::{Connection, Kind},
    util::{self, Container, create_inlay_hint, create_semantic_token, name_to_url},
};

impl WorkGroup {
    pub fn did_save(&mut self, toolbox: ToolBox, params: DidSaveTextDocumentParams) {
        match self {
            WorkGroup::Root(root) => match &mut root.mode {
                RootMode::Dashboard(_) => (),
                RootMode::CommitInput => {
                    let author = toolbox.office.repo.author_from_env().unwrap();
                    let committer = toolbox.office.repo.committer_from_env().unwrap();
                    let mut index = toolbox.office.repo.index().unwrap();
                    let tree_id = index.write_tree().unwrap();
                    let tree = toolbox.office.repo.find_tree(tree_id).unwrap();
                    let mut current_delta = RefCell::new(PathBuf::new());

                    let res = match toolbox.office.repo.head().ok() {
                        Some(head) => {
                            let parent = head.peel_to_commit().unwrap();
                            // Existing commit
                            if toolbox.office.hunk_filter.is_empty() {
                                toolbox.office.repo.commit(
                                    Some("HEAD"),
                                    &author,
                                    &committer,
                                    params.text.unwrap_or_default().trim_start(),
                                    &tree,
                                    &[&parent],
                                )
                            } else {
                                let head_tree = head.peel_to_tree().unwrap();
                                let diff = toolbox
                                    .office
                                    .repo
                                    .diff_tree_to_index(Some(&head_tree), None, None)
                                    .unwrap();
                                let mut opts = ApplyOptions::new();
                                opts.delta_callback(|delta| {
                                    if let Some(delta) = delta {
                                        *current_delta.borrow_mut() =
                                            delta.new_file().path().unwrap().to_path_buf();
                                    }
                                    true
                                });
                                opts.hunk_callback(|hunk| {
                                    //let current_delta = current_delta.clone();
                                    let ret = match hunk {
                                        Some(hunk) => {
                                            let hunk_id = (hunk.new_start(), hunk.old_start());
                                            match toolbox
                                                .office
                                                .hunk_filter
                                                .get(&*current_delta.borrow())
                                            {
                                                Some(h) => match h.get(&hunk_id) {
                                                    Some(active) => *active,
                                                    None => false,
                                                },
                                                None => false,
                                            }
                                        }
                                        None => false,
                                    };
                                    ret
                                });
                                let mut new_index = toolbox
                                    .office
                                    .repo
                                    .apply_to_tree(&head_tree, &diff, Some(&mut opts))
                                    .unwrap();
                                let tree_oid =
                                    new_index.write_tree_to(&toolbox.office.repo).unwrap();
                                let new_tree = toolbox.office.repo.find_tree(tree_oid).unwrap();
                                toolbox.office.repo.commit(
                                    Some("HEAD"),
                                    &author,
                                    &committer,
                                    params.text.unwrap_or_default().trim_start(),
                                    &new_tree,
                                    &[&parent],
                                )
                            }
                        }
                        None => toolbox.office.repo.commit(
                            Some("HEAD"),
                            &author,
                            &committer,
                            params.text.unwrap_or_default().as_ref(),
                            &tree,
                            &[],
                        ),
                    };
                    if let Ok(_) = res {
                        //root.mode = RootMode::Dashboard;
                        toolbox.lsp_conn.send(Kind::Other(
                            app::Command::ChangeRootMode {
                                uri: params.text_document.uri,
                                mode: RootMode::Dashboard(true),
                            }
                            .into(),
                        ));
                    }
                }
                RootMode::TagInput { oid } => {
                    let input = match params.text {
                        Some(text) => text,
                        None => return,
                    };
                    let mut line = input.lines();
                    let name = match line.next() {
                        Some(name) => name,
                        None => return,
                    };
                    //Commit::amend(&self, update_ref, author, committer, message_encoding, message, tree)
                    let message = line.collect::<Vec<_>>().join("\n");
                    let oid = root.commits[oid];
                    let commit = toolbox.office.repo.find_commit(oid).unwrap();
                    let signature = toolbox.office.repo.signature().unwrap();
                    if let Ok(_) = toolbox.office.repo.tag(
                        name,
                        commit.as_object(),
                        &signature,
                        &message,
                        false,
                    ) {
                        toolbox.lsp_conn.send(Kind::Other(MaAction::Command {
                            command: app::Command::ChangeRootMode {
                                uri: params.text_document.uri,
                                mode: RootMode::Dashboard(true),
                            },
                        }));
                    }
                }
                RootMode::RemoteInput => {
                    let input = match params.text {
                        Some(text) => text,
                        None => return,
                    };
                    let mut line = input.lines();
                    let name = match line.next() {
                        Some(name) => name,
                        None => return,
                    };
                    let url = match line.next() {
                        Some(url) => url,
                        None => return,
                    };
                    if let Err(e) = toolbox.office.repo.remote(name, url) {
                        return eprintln!("{}", e.to_string());
                    }
                    toolbox.lsp_conn.send(Kind::Other(MaAction::Command {
                        command: app::Command::ChangeRootMode {
                            uri: params.text_document.uri,
                            mode: RootMode::Dashboard(true),
                        },
                    }));
                }
                RootMode::BranchInput => todo!(),
            },
            WorkGroup::TaskList(tl) => {
                let format = tl.rebuild();
                toolbox.lsp_conn.send(Kind::Other(MaAction::FillContent {
                    url: params.text_document.uri,
                    content: format,
                    range: Range {
                        start: Position::new(0, 0),
                        end: Position::new(1000, 0),
                    },
                }));
            }
            _ => (),
        }
    }

    pub fn did_open(&mut self, toolbox: ToolBox, params: DidOpenTextDocumentParams) {}

    pub fn did_close(&mut self, toolbox: ToolBox, params: DidCloseTextDocumentParams) {
        match self {
            WorkGroup::DiffIndex(diff_index) => {
                toolbox.office.hunk_filter.clear();
                toolbox
                    .lsp_conn
                    .send(Kind::Other(MaAction::DeleteWorkgroup {
                        key: params.text_document.uri,
                    }));
            }
            _ => (),
        }
    }
}

impl WorkGroup {
    pub fn hover(&mut self, toolbox: ToolBox, id: RequestId, params: HoverParams) {
        match self {
            WorkGroup::Root(root) => (),
            WorkGroup::Diff(diff) => (),

            _ => (),
        }
    }

    pub fn goto_definition(
        &mut self,
        mut toolbox: ToolBox,
        id: RequestId,
        params: GotoDefinitionParams,
    ) {
        match self {
            WorkGroup::Root(root) => {
                root.goto_definition(&mut toolbox, params.text_document_position_params);
            }
            WorkGroup::Diff(diff) => {
                diff.goto_definition(&toolbox, (id, params.text_document_position_params));
            }
            WorkGroup::DiffIndex(diff_index) => {
                diff_index.goto_definition(toolbox, params, id);
            }
            WorkGroup::BranchList(bl) => {
                bl.goto_definition(&toolbox, params.text_document_position_params);
            }
            WorkGroup::TaskList(tl) => {
                tl.goto_definition(toolbox, id, params);
            }
            WorkGroup::TreeIndex(ti) => {
                ti.goto_definition(toolbox, params, id);
            }
            _ => (),
        }
    }

    pub fn code_action(&mut self, toolbox: ToolBox, id: RequestId, params: CodeActionParams) {
        let mut ret = CodeActionResponse::new();
        match self {
            WorkGroup::Root(root) => {
                root.code_action(toolbox.office, params, &mut ret);
            }
            WorkGroup::BranchList(bl) => {
                bl.code_action(toolbox.office, params, &mut ret);
            }

            _ => (),
        }
        toolbox.lsp_conn.send(Kind::Main(
            Response {
                id,
                response_result: Ok(to_value(Some(ret)).unwrap()),
            }
            .into(),
        ));
    }

    pub fn inlay_hint(&mut self, toolbox: ToolBox, id: RequestId, params: InlayHintParams) {
        let mut ret = Vec::<InlayHint>::new();
        match self {
            WorkGroup::Root(root) => {
                root.inlay_hint(
                    (params.range.start.line, params.range.end.line),
                    toolbox.office,
                    &mut ret,
                );
            }
            WorkGroup::Diff(diff) => {
                diff.inlay_hint(
                    (params.range.start.line, params.range.end.line),
                    toolbox.office,
                    &mut ret,
                );
            }
            WorkGroup::DiffIndex(diff_index) => {
                diff_index.inlay_hint((params.range.start.line, params.range.end.line), &mut ret);
            }
            WorkGroup::BranchList(bl) => {
                bl.inlay_hint((params.range.start.line, params.range.end.line), &mut ret);
            }
            WorkGroup::TaskList(tl) => {
                tl.inlay_hint((params.range.start.line, params.range.end.line), &mut ret);
            }
            _ => (),
        }

        toolbox
            .lsp_conn
            .send(Kind::Main(Message::Response(Response {
                id,
                response_result: Ok(to_value(ret).unwrap()),
            })));
    }

    pub fn semantic_token(
        &mut self,
        toolbox: ToolBox,
        id: RequestId,
        _params: SemanticTokensParams,
    ) {
        let mut data: Vec<SemanticToken> = vec![];

        match self {
            WorkGroup::Root(root) => {
                root.semantic_token(&mut data);
            }
            WorkGroup::DiffIndex(diff_index) => {
                diff_index.semantic_token(&toolbox, &mut data);
            }
            WorkGroup::BranchList(bl) => {
                bl.semantic_token(&toolbox, &mut data);
            }
            WorkGroup::TaskList(tl) => {
                tl.semantic_token(&mut data);
            }
            WorkGroup::TreeIndex(ti) => {
                ti.semantic_token(&mut data);
            }
            _ => (),
        }
        let st = SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        });
        toolbox
            .lsp_conn
            .send(Kind::Main(Message::Response(Response {
                id,
                response_result: Ok(to_value(st).unwrap()),
            })));
    }
}

pub struct ToolBox<'ma> {
    pub office: &'ma mut Office,
    pub lsp_conn: &'ma Sender<Kind<Message, MaAction>>,
    //pub ma_conn: &'ma Sender<MaAction>,
}

const HASH_LENGTH: usize = 7;

pub enum WorkGroup {
    Root(Root),
    Diff(Diff),
    MergeConflict(MergeConflict),
    DiffIndex(DiffIndex),
    TaskList(TodoList),
    BranchList(BranchList),
    TreeIndex(TreeIndex),
    //BranchInfo(BranchInfo)
    //TagInfo(TagInfo)
}

pub struct Root {
    status: Container<(PathBuf, Status)>,
    head_branch: String,
    branch: Container<Branch>,
    remote: Container<Remote>,
    //remote_activity: Container<RemoteActivity>,
    tag: Container<String>,
    commits: Container<Oid>,
    view: Container<RootView>,
    mode: RootMode,
    //url: Uri,
}

pub struct Branch {
    pub name: String,
    pub anal: MergeAnalysis,
    pub ahead: usize,
    pub behind: usize,
}

impl Branch {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            anal: MergeAnalysis::empty(),
            ahead: 0,
            behind: 0,
        }
    }
}

pub struct Remote {
    name: String,
    activity: RemoteActivity, //error: Option<String>,
}

pub enum RemoteActivity {
    None,
    Push(GitPush),
    Pull,
}

impl Remote {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            activity: RemoteActivity::None,
        }
    }
}

#[derive(PartialEq, Debug, Serialize, Deserialize)]
pub enum RootMode {
    Dashboard(bool),
    CommitInput,
    TagInput { oid: usize },
    RemoteInput,
    BranchInput,
}

impl RootMode {
    const SPACE: char = ' ';
    const TAB: char = '\t';

    fn get(&mut self) -> char {
        match self {
            RootMode::Dashboard(b) => {
                *b = !*b;
                if *b {
                    Self::SPACE
                } else {
                    Self::TAB
                }
            },
            _ => Self::SPACE
        }
    }
}

enum RootView {
    LineBreak,
    HeadFile,
    HeadLabel,
    BranchMember(usize),
    RemoteLabel,
    RemoteMember(usize),
    TagLabel,
    TagMember(usize),
    StatusLabel,
    StatusMember(usize),
    CommitLabel,
    CommitMember(usize),
}

impl Root {
    pub fn new() -> Self {
        Self {
            status: Container::new(),
            head_branch: "".into(),
            branch: Container::new(),
            remote: Container::new(),
            //remote_activity: Container::new(),
            tag: Container::new(),
            commits: Container::new(),
            view: Container::new(),
            mode: RootMode::Dashboard(true),
        }
    }

    pub fn format(&self) -> String {
        let mut format = String::new();
        //let mut opt = ApplyOptions::new();

        self.view
            .inner()
            .iter()
            .for_each(|root_view| match root_view {
                RootView::LineBreak | RootView::HeadFile => format.push_str("\n"),
                RootView::HeadLabel => {
                    format.push_str("# Head\n");
                }
                RootView::BranchMember(member) => {
                    format.push_str(&format!("{}\n", &self.branch[member].name));
                }
                RootView::RemoteLabel => {
                    format.push_str("# Remote\n");
                }
                RootView::RemoteMember(i) => {
                    let member = &self.remote[*i];
                    format.push_str(&member.name);
                    format.push_str("\n");
                }
                RootView::TagLabel => {
                    format.push_str("# Tag\n");
                }
                RootView::TagMember(i) => {
                    let member = &self.tag[*i];
                    format.push_str(member);
                    format.push_str("\n");
                }
                RootView::StatusLabel => {
                    format.push_str("# Worktree\n");
                }
                RootView::StatusMember(i) => {
                    let (member, _) = &self.status[*i];
                    format.push_str(&member.to_string_lossy());
                    format.push_str("\n");
                }
                RootView::CommitLabel => {
                    format.push_str("# Recent Commits\n");
                }
                RootView::CommitMember(i) => {
                    let member = &self.commits[*i];
                    format.push_str(&member.to_string()[0..HASH_LENGTH]);
                    format.push_str("\n");
                }
            });
        format
    }

    pub fn build_view(&mut self) {
        self.view.inner_mut().clear();
        self.view.push(RootView::HeadFile);

        self.view.push(RootView::HeadLabel);
        self.branch.inner().iter().enumerate().for_each(|(i, _)| {
            self.view.push(RootView::BranchMember(i));
        });

        self.view.push(RootView::RemoteLabel);
        self.remote.inner().iter().enumerate().for_each(|(i, _)| {
            self.view.push(RootView::RemoteMember(i));
        });
        self.view.push(RootView::TagLabel);
        self.tag.inner().iter().enumerate().for_each(|(i, _)| {
            self.view.push(RootView::TagMember(i));
        });
        self.view.push(RootView::LineBreak);
        self.view.push(RootView::StatusLabel);
        self.status.inner().iter().enumerate().for_each(|(i, _)| {
            self.view.push(RootView::StatusMember(i));
        });
        self.view.push(RootView::LineBreak);
        self.view.push(RootView::CommitLabel);
        self.commits.inner().iter().enumerate().for_each(|(i, _)| {
            self.view.push(RootView::CommitMember(i));
        });
    }

    pub fn fill_status(&mut self, office: &Office) {
        self.status.inner_mut().clear();
        office
            .repo
            .statuses(Some(
                StatusOptions::new()
                    .include_untracked(true)
                    .recurse_untracked_dirs(true),
            ))
            .map(|status| {
                for entry in status.iter() {
                    self.status
                        .push((PathBuf::from(entry.path().unwrap()), entry.status()));
                }
            });
    }

    pub fn fill_branch(&mut self, office: &Office) {
        self.branch.inner_mut().clear();
        let head_commit = office.repo.head().unwrap().peel_to_commit().unwrap();
        office
            .repo
            .branches(Some(BranchType::Local))
            .map(|branches| {
                branches.for_each(|branch| {
                    branch.map(|(branch, _)| {
                        let name = branch.name().unwrap_or_default().unwrap_or_default();
                        if name == self.head_branch {
                            return;
                        }
                        let branch_ref = branch.get();
                        let mut b = Branch::new(name);
                        let annotated = office
                            .repo
                            .reference_to_annotated_commit(branch_ref)
                            .unwrap();
                        let (anal, _) = office.repo.merge_analysis(&[&annotated]).unwrap();
                        b.anal = anal;
                        office
                            .repo
                            .graph_ahead_behind(
                                branch_ref.peel_to_commit().unwrap().id(),
                                head_commit.id(),
                            )
                            .map(|(ahead, behind)| {
                                b.ahead = ahead;
                                b.behind = behind;
                            });
                        self.branch.push(b);
                    });
                });
            });
    }

    pub fn fill_root(&mut self, office: &mut Office) {
        let head = office.repo.head().unwrap();

        self.head_branch = head.shorthand().unwrap().to_string();
        self.remote.inner_mut().clear();

        self.fill_branch(office);

        office.repo.remotes().map(|remotes| {
            for name in remotes.iter().flatten() {
                if let Some(name) = name {
                    self.remote.push(Remote::new(name));
                }
            }
        });

        self.fill_status(office);

        self.tag.inner_mut().clear();
        office.repo.tag_names(None).map(|tags| {
            for tag in tags.iter().flatten() {
                if let Some(tag) = tag {
                    self.tag.push(tag.into());
                }
            }
        });

        self.commits.inner_mut().clear();
        office.repo.revwalk().map(|mut revwalk| {
            revwalk.push(head.target().unwrap());
            for oid in revwalk.take(10) {
                if let Ok(oid) = oid {
                    self.commits.push(oid);
                }
            }
        });
    }

    pub fn refresh(&mut self, url: Uri, lsp_conn: &Sender<Kind<Message, MaAction>>) {
        let mut wf = HashMap::new();
        let mut content = self.format();
        content.push(self.mode.get());
        wf.insert(
            url,
            vec![TextEdit {
                new_text: content,
                range: Range {
                    start: Position::new(0, 0),
                    end: Position::new(1000, 0),
                },
            }],
        );
        let we = ApplyWorkspaceEditParams {
            label: None,
            edit: WorkspaceEdit {
                changes: Some(wf),
                ..Default::default()
            },
        };
        Connection::combo_req(
            [
                (ApplyWorkspaceEdit::METHOD, to_value(we).unwrap_or_default()),
                //(InlayHintRefreshRequest::METHOD, to_value(()).unwrap()),
            ],
            lsp_conn,
        );
    }
}

impl Root {
    fn goto_definition(&self, toolbox: &mut ToolBox, params: TextDocumentPositionParams) {
        match &self.view[params.position.line as usize] {
            RootView::LineBreak => (),
            RootView::HeadFile => (),
            RootView::RemoteLabel => (),
            RootView::RemoteMember(_) => (),
            RootView::TagLabel => (),
            RootView::HeadLabel => {
                BranchList::new(&self.head_branch, toolbox.office).map(|(bl, path, format)| {
                    if let Err(e) = fs::create_dir_all(path.parent().unwrap()) {
                        eprintln!("{}", e.to_string());
                        return;
                    }
                    if let Err(e) = fs::write(&path, &format) {
                        eprintln!("{}", e.to_string());
                        return;
                    }
                    let workgroup = WorkGroup::BranchList(bl);
                    let uri = name_to_url(&path).unwrap();
                    toolbox
                        .lsp_conn
                        .send(Kind::Other(MaAction::RegisterWorkgroup {
                            key: uri.clone(),
                            workgroup,
                            office_id: toolbox.office.o_id,
                        }));
                    toolbox.lsp_conn.send(Kind::Main(
                        lsp_server::Request {
                            id: RequestId::from(1),
                            method: ShowDocument::METHOD.into(),
                            params: to_value(ShowDocumentParams {
                                uri,
                                external: None,
                                take_focus: Some(true),
                                selection: None,
                            })
                            .unwrap(),
                        }
                        .into(),
                    ));
                });
            }
            RootView::BranchMember(member) => {
                BranchList::new(&self.branch[member].name, toolbox.office).map(
                    |(bl, path, format)| {
                        if let Err(e) = fs::create_dir_all(path.parent().unwrap()) {
                            eprintln!("{}", e.to_string());
                            return;
                        }
                        if let Err(e) = fs::write(&path, &format) {
                            eprintln!("{}", e.to_string());
                            return;
                        }
                        let workgroup = WorkGroup::BranchList(bl);
                        let uri = name_to_url(&path).unwrap();
                        toolbox
                            .lsp_conn
                            .send(Kind::Other(MaAction::RegisterWorkgroup {
                                key: uri.clone(),
                                workgroup,
                                office_id: toolbox.office.o_id,
                            }));
                        toolbox.lsp_conn.send(Kind::Main(
                            lsp_server::Request {
                                id: RequestId::from(1),
                                method: ShowDocument::METHOD.into(),
                                params: to_value(ShowDocumentParams {
                                    uri,
                                    external: None,
                                    take_focus: Some(true),
                                    selection: None,
                                })
                                .unwrap(),
                            }
                            .into(),
                        ));
                    },
                );
            }
            RootView::TagMember(member) => {
                let tag = &self.tag[member];
                let reference = match toolbox
                    .office
                    .repo
                    .find_reference(&format!("refs/tags/{tag}"))
                {
                    Ok(reference) => reference,
                    Err(_) => return,
                };
                let object = reference.peel(git2::ObjectType::Any).unwrap();
                match object.kind().unwrap() {
                    git2::ObjectType::Commit => {
                        let oid = object.id();
                        toolbox.lsp_conn.send(Kind::Other(MaAction::OpenDiff {
                            uri: params.text_document.uri,
                            oid,
                        }));
                    }
                    git2::ObjectType::Tree => {
                        //toolbox.lsp_conn.send(Kind::Other(MaAction::OpenTree { uri: params.text_document.uri, tree_id: object.id() }));
                    }
                    _ => (),
                }
            }
            RootView::StatusLabel => {
                let index = match toolbox.office.repo.index() {
                    Ok(index) => {
                        if index.is_empty() {
                            return;
                        }
                        index
                    }
                    Err(_) => return,
                };
                let commit_head = match toolbox.office.repo.head() {
                    Ok(head) => match head.peel_to_commit() {
                        Ok(commit) => commit,
                        Err(_) => return,
                    },
                    Err(_) => return,
                };
                let tree = commit_head.tree().ok();
                let diff =
                    match toolbox
                        .office
                        .repo
                        .diff_tree_to_index(tree.as_ref(), Some(&index), None)
                    {
                        Ok(diff) => diff,
                        Err(_) => return,
                    };
                if diff.deltas().len() == 0 {
                    return;
                }
                let mut diff_index = DiffIndex::new(commit_head.id());
                //diff_index.parent_oid
                //let mut format = String::new();
                let path = toolbox
                    .office
                    .repo
                    .path()
                    .join(App::NAME)
                    .join(&self.head_branch)
                    .join("index.diff");
                let format = diff_index.build(&diff, &mut toolbox.office.hunk_filter);
                if let Err(e) = fs::create_dir_all(path.parent().unwrap()) {
                    eprintln!("{}", e.to_string());
                    return;
                }
                if let Err(e) = fs::write(&path, &format) {
                    eprintln!("{}", e.to_string());
                    return;
                }
                let workgroup = WorkGroup::DiffIndex(diff_index);
                let uri = name_to_url(&path).unwrap();
                toolbox
                    .lsp_conn
                    .send(Kind::Other(MaAction::RegisterWorkgroup {
                        key: uri.clone(),
                        workgroup,
                        office_id: toolbox.office.o_id,
                    }));
                toolbox.lsp_conn.send(Kind::Main(
                    lsp_server::Request {
                        id: RequestId::from(1),
                        method: ShowDocument::METHOD.into(),
                        params: to_value(ShowDocumentParams {
                            uri,
                            external: None,
                            take_focus: Some(true),
                            selection: None,
                        })
                        .unwrap(),
                    }
                    .into(),
                ));
            }
            RootView::StatusMember(_) => (),
            RootView::CommitLabel => (),
            RootView::CommitMember(member) => {
                toolbox.lsp_conn.send(Kind::Other(MaAction::OpenDiff {
                    uri: params.text_document.uri,
                    oid: self.commits[member],
                }));
            }
        }
    }

    fn inlay_hint(
        &self,
        (start_line, end_line): (u32, u32),
        office: &Office,
        ret: &mut Vec<InlayHint>,
    ) {
        match &self.mode {
            RootMode::CommitInput => {
                ret.push(create_inlay_hint(0, 0, "Waiting for commit message"));
            }
            RootMode::Dashboard(_) => {
                for i in start_line..end_line {
                    self.view.get(i as usize).map(|view| match view {
                        RootView::LineBreak => (),
                        RootView::HeadFile => {
                            ret.push(create_inlay_hint(
                                i,
                                0,
                                office.repo.workdir().unwrap().to_string_lossy(),
                            ));
                        }
                        RootView::HeadLabel => {
                            ret.push(create_inlay_hint(i, 7, format!(" {}", &self.head_branch)));
                        }
                        RootView::BranchMember(member) => {
                            let branch = &self.branch[member];
                            ret.push(create_inlay_hint(i, 0, "  "));
                            ret.push(create_inlay_hint(
                                i,
                                branch.name.len() as u32,
                                format!(" * {}, {}", branch.ahead, branch.behind),
                            ));
                            //let head = office.repo.head().unwrap().peel_to_commit().unwrap();
                        }
                        RootView::RemoteLabel => (),
                        RootView::RemoteMember(member) => {
                            let remote = &self.remote[member];
                            let res = office.repo.find_remote(&remote.name).unwrap();
                            ret.push(create_inlay_hint(i, 0, "  "));
                            let content = format!(" * {}", res.url().unwrap());

                            ret.push(create_inlay_hint(i, remote.name.len() as u32, &content));
                            match &remote.activity {
                                RemoteActivity::None => (),
                                RemoteActivity::Push(git_push) => match git_push {
                                    GitPush::Packing { percentage, stage } => {
                                        let stage = match stage {
                                            PackBuilderStage::AddingObjects => {
                                                format!("Adding objects: {percentage}%")
                                            }
                                            PackBuilderStage::Deltafication => {
                                                format!("Delta compression: {percentage}%")
                                            }
                                        };
                                        ret.push(create_inlay_hint(
                                            i,
                                            content.len() as u32,
                                            format!("* {stage}"),
                                        ));
                                    }
                                    GitPush::Transfer { percentage } => {
                                        ret.push(create_inlay_hint(
                                            i,
                                            content.len() as u32,
                                            format!(" * Transferring data: {percentage}%"),
                                        ));
                                    }
                                    GitPush::Error { message } => {
                                        ret.push(create_inlay_hint(
                                            i,
                                            content.len() as u32,
                                            format!(" * Error: {message}"),
                                        ));
                                    }
                                    GitPush::Done => {
                                        ret.push(create_inlay_hint(
                                            i,
                                            content.len() as u32,
                                            " * Done!",
                                        ));
                                    }
                                },
                                RemoteActivity::Pull => (),
                            }
                        }
                        RootView::TagLabel => (),
                        RootView::TagMember(member) => {
                            let tag = &self.tag[member];
                            let find = office.repo.find_tag(
                                office
                                    .repo
                                    .refname_to_id(&format!("refs/tags/{tag}"))
                                    .unwrap(),
                            );
                            find.map(|find| {
                                ret.push(create_inlay_hint(i, 0, "  "));
                                if let Ok(Some(message)) = find.message() {
                                    let content = format!(" * {}", message.trim_end());
                                    ret.push(create_inlay_hint(i, tag.len() as u32, content));
                                }
                            });
                        }
                        RootView::StatusLabel => (),
                        RootView::StatusMember(member) => {
                            let (_, status) = &self.status[*member];
                            let staged = if status.contains(Status::INDEX_NEW) {
                                "A"
                            } else if status.contains(Status::INDEX_MODIFIED) {
                                "M"
                            } else if status.contains(Status::INDEX_DELETED) {
                                "D"
                            } else if status.contains(Status::INDEX_RENAMED) {
                                "R"
                            } else if status.contains(Status::INDEX_TYPECHANGE) {
                                "T"
                            } else {
                                " "
                            };

                            let unstaged = if status.contains(Status::WT_NEW) {
                                "A"
                            } else if status.contains(Status::WT_MODIFIED) {
                                "M"
                            } else if status.contains(Status::WT_DELETED) {
                                "D"
                            } else if status.contains(Status::WT_RENAMED) {
                                "R"
                            } else if status.contains(Status::WT_TYPECHANGE) {
                                "T"
                            } else {
                                " "
                            };
                            ret.push(create_inlay_hint(
                                i,
                                0,
                                format!("  {} │ {} * ", staged, unstaged),
                            ));
                        }
                        RootView::CommitLabel => (),
                        RootView::CommitMember(member) => {
                            let commit = &self.commits[member];
                            let com = office.repo.find_commit(*commit).unwrap();
                            ret.push(create_inlay_hint(i, 0, "  "));
                            let mut line = com.message().unwrap().lines();
                            if let Some(message) = line.next() {
                                ret.push(create_inlay_hint(
                                    i,
                                    HASH_LENGTH as u32,
                                    format!(" * {}", message),
                                ));
                            }
                        }
                    });
                }
            }
            RootMode::TagInput { .. } => {
                ret.push(create_inlay_hint(0, 0, "Tag name: "));
                ret.push(create_inlay_hint(1, 0, "Tag message: "));
            }
            RootMode::RemoteInput => {
                ret.push(create_inlay_hint(0, 0, "Remote name: "));
                ret.push(create_inlay_hint(1, 0, "Remote url: "));
            }
            RootMode::BranchInput => {
                ret.push(create_inlay_hint(0, 0, "Insert branch name: "));
            }
        }
    }

    fn semantic_token(&self, ret: &mut Vec<SemanticToken>) {
        let mut current_line_token = 0u32;
        let mut prev_line_token = 0u32;
        self.view
            .inner()
            .iter()
            .enumerate()
            .for_each(|(line, view)| match view {
                RootView::CommitLabel
                | RootView::StatusLabel
                | RootView::LineBreak
                | RootView::HeadFile
                | RootView::HeadLabel
                | RootView::RemoteLabel
                | RootView::TagLabel => (),
                RootView::BranchMember(member) => {
                    let branch = &self.branch[member];
                    current_line_token = line as u32;
                    let delta = current_line_token - prev_line_token;
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        branch.name.len() as u32,
                        SemanticTokenList::NAMESPACE,
                    ));
                    prev_line_token = current_line_token;
                }
                RootView::RemoteMember(member) => {
                    let remote = &self.remote[member];
                    current_line_token = line as u32;
                    let delta = current_line_token - prev_line_token;
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        remote.name.len() as u32,
                        SemanticTokenList::TYPE,
                    ));
                    prev_line_token = current_line_token;
                }
                RootView::TagMember(member) => {
                    let remote = &self.tag[member];
                    current_line_token = line as u32;
                    let delta = current_line_token - prev_line_token;
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        remote.len() as u32,
                        SemanticTokenList::KEYWORD,
                    ));
                    prev_line_token = current_line_token;
                }
                RootView::StatusMember(member) => {
                    let (remote, _) = &self.status[member];
                    current_line_token = line as u32;
                    let delta = current_line_token - prev_line_token;
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        remote.to_string_lossy().len() as u32,
                        SemanticTokenList::FUNCTION,
                    ));
                    prev_line_token = current_line_token;
                }
                RootView::CommitMember(member) => {
                    let remote = &self.commits[member];
                    current_line_token = line as u32;
                    let delta = current_line_token - prev_line_token;
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        remote.to_string().len() as u32,
                        SemanticTokenList::STRUCT,
                    ));
                    prev_line_token = current_line_token;
                }
            });
    }

    fn code_action(
        &mut self,
        office: &Office,
        params: CodeActionParams,
        ret: &mut CodeActionResponse,
    ) {
        match &self.mode {
            RootMode::Dashboard(_) => match &self.view[params.range.start.line as usize] {
                RootView::LineBreak => (),
                RootView::HeadFile => {
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: "Reload".into(),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::Reload {
                            uri: params.text_document.uri,
                        }
                        .into(),
                    }));
                }
                RootView::HeadLabel => (),
                // []:: Branch Extravaganza
                // li:: Delete
                //  +:: Add mechanism to delete a branch, duh!
                // li:: Rename
                //  +:: Add mechanism to rename a branch, duh!
                RootView::BranchMember(member) => {
                    let branch = &self.branch[member];
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: format!("Switch branch to {}", &branch.name),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::SwitchBranch {
                            uri: params.text_document.uri.clone(),
                            branch: branch.name.clone(),
                        }
                        .into(),
                    }));
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: format!("Merge {} with HEAD", &branch.name),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::MergeBranch {
                            uri: params.text_document.uri,
                            branch_id: *member,
                        }
                        .into(),
                    }));
                }
                RootView::RemoteLabel => {
                    let mut vec = vec![];
                    for (i, _) in self.remote.inner().iter().enumerate() {
                        vec.push(
                            app::Command::PushRemote {
                                uri: params.text_document.uri.clone(),
                                remote_id: i,
                                refspec: format!(
                                    "refs/heads/{0}:refs/heads/{0}",
                                    &self.head_branch
                                ),
                            }
                            .to_value(),
                        );
                    }
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: format!("Push to every remote"),
                        command: MaAction::COMMAND.into(),
                        arguments: Some(vec),
                    }));
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: "Add new remote".into(),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::ChangeRootMode {
                            uri: params.text_document.uri,
                            mode: RootMode::RemoteInput,
                        }
                        .into(),
                    }));
                }
                // []:: Remote Extravaganza!
                // li:: Remove
                //  +:: Add a way to remove a chosen remote
                // li:: Mutate
                //  +:: A way to change it's name or url it point to!
                RootView::RemoteMember(member) => {
                    let remote = &self.remote[member];
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: format!("Push {} to {}", self.head_branch, &remote.name),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::PushRemote {
                            uri: params.text_document.uri.clone(),
                            remote_id: *member,
                            refspec: format!("refs/heads/{0}:refs/heads/{0}", &self.head_branch),
                        }
                        .into(),
                    }));
                    //return;
                }
                RootView::TagLabel => (),

                // []:: Tag Extravaganza
                // li:: Remove
                //  +:: Add a way to remove a tag!
                // li :: Mutate
                // +:: Add a way to change tag name
                // +:: or description or commit it points to
                RootView::TagMember(member) => {
                    let tag = &self.tag[member];
                    for (remote_id, remote) in self.remote.inner().iter().enumerate() {
                        ret.push(CodeActionOrCommand::Command(Command {
                            title: format!("Push tag {} to {}", tag, &remote.name),
                            command: MaAction::COMMAND.into(),
                            arguments: app::Command::PushRemote {
                                uri: params.text_document.uri.clone(),
                                remote_id,
                                refspec: format!("refs/tags/{0}:refs/tags/{0}", tag),
                            }
                            .into(),
                        }));
                    }
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: format!("Delete {tag}"),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::RemoveTag {
                            uri: params.text_document.uri,
                            tag_id: *member,
                        }
                        .into(),
                    }));
                }
                RootView::StatusLabel => {
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: "Stage all".into(),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::StageAll {
                            uri: params.text_document.uri.clone(),
                        }
                        .into(),
                    }));
                    if !self.status.inner().is_empty() {
                        ret.push(CodeActionOrCommand::Command(Command {
                            title: "Commit changes".into(),
                            command: MaAction::COMMAND.into(),
                            arguments: app::Command::ChangeRootMode {
                                uri: params.text_document.uri,
                                mode: RootMode::CommitInput,
                            }
                            .into(),
                        }));
                    }
                }
                RootView::StatusMember(path) => {
                    let (file, status) = &self.status[path];
                    let staged = status.intersects(
                        Status::INDEX_NEW
                            | Status::INDEX_MODIFIED
                            | Status::INDEX_DELETED
                            | Status::INDEX_RENAMED
                            | Status::INDEX_TYPECHANGE,
                    );
                    if staged {
                        ret.push(CodeActionOrCommand::Command(Command {
                            title: format!("Restage {}", file.to_string_lossy()),
                            command: MaAction::COMMAND.into(),
                            arguments: app::Command::StageFile {
                                uri: params.text_document.uri.clone(),
                                path: *path,
                            }
                            .into(),
                        }));
                        ret.push(CodeActionOrCommand::Command(Command {
                            title: format!("Unstage {}", file.to_string_lossy()),
                            command: MaAction::COMMAND.into(),
                            arguments: app::Command::UnstageFile {
                                uri: params.text_document.uri,
                                path: *path,
                            }
                            .into(),
                        }));
                    } else {
                        ret.push(CodeActionOrCommand::Command(Command {
                            title: format!("Stage {}", file.to_string_lossy()),
                            command: MaAction::COMMAND.into(),
                            arguments: app::Command::StageFile {
                                uri: params.text_document.uri,
                                path: *path,
                            }
                            .into(),
                        }));
                    }
                }
                RootView::CommitLabel => (),
                RootView::CommitMember(member) => {
                    ret.push(CodeActionOrCommand::Command(Command {
                        title: "Add tag".into(),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::ChangeRootMode {
                            uri: params.text_document.uri.clone(),
                            mode: RootMode::TagInput { oid: *member },
                        }
                        .into(),
                    }));

                    ret.push(CodeActionOrCommand::Command(Command {
                        title: "Open snapshot".into(),
                        command: MaAction::COMMAND.into(),
                        arguments: app::Command::OpenTree {
                            uri: params.text_document.uri,
                            oid_id: *member,
                        }
                        .into(),
                    }));
                }
            },
            RootMode::CommitInput => {
                ret.push(CodeActionOrCommand::Command(Command {
                    title: "Cancel commit".into(),
                    command: MaAction::COMMAND.into(),
                    arguments: app::Command::ChangeRootMode {
                        uri: params.text_document.uri,
                        mode: RootMode::Dashboard(true),
                    }
                    .into(),
                }));
            }
            RootMode::TagInput { .. } => {
                ret.push(CodeActionOrCommand::Command(Command {
                    title: "Cancel tagging".into(),
                    command: MaAction::COMMAND.into(),
                    arguments: app::Command::ChangeRootMode {
                        uri: params.text_document.uri,
                        mode: RootMode::Dashboard(true),
                    }
                    .into(),
                }));
            }
            RootMode::RemoteInput => todo!(),
            RootMode::BranchInput => todo!(),
        }
    }
}

impl WorkGroup {
    pub fn stage_file(&mut self, toolbox: ToolBox, uri: Uri, path: usize) {
        match self {
            WorkGroup::Root(root) => {
                let (path_buf, status) = &root.status[path];
                let mut index = match toolbox.office.repo.index() {
                    Ok(index) => index,
                    Err(_) => return,
                };
                if status.is_wt_deleted() {
                    index.remove_path(path_buf);
                } else {
                    index.add_path(path_buf);
                }
                index.write();
                root.fill_status(toolbox.office);
                root.build_view();

                root.refresh(uri, toolbox.lsp_conn);
            }
            WorkGroup::Diff(diff) => (),
            _ => (),
        }
    }

    pub fn unstage_file(&mut self, toolbox: ToolBox, uri: Uri, path: usize) {
        match self {
            WorkGroup::Root(root) => {
                let (path_buf, _) = &root.status[path];
                let mut index = match toolbox.office.repo.index() {
                    Ok(index) => index,
                    Err(_) => return,
                };
                index.remove_path(&path_buf);
                index.write();
                root.fill_status(toolbox.office);
                root.build_view();

                root.refresh(uri, toolbox.lsp_conn);
            }
            WorkGroup::Diff(diff) => (),
            _ => (),
        }
    }

    pub fn stage_all(&mut self, toolbox: ToolBox, uri: Uri) {
        match self {
            WorkGroup::Root(root) => {
                //let (path_buf, status) = &root.status[path];
                let mut index = match toolbox.office.repo.index() {
                    Ok(index) => index,
                    Err(_) => return,
                };
                index.add_all(["*"].iter(), IndexAddOption::DEFAULT, None);
                index.write();
                root.fill_status(toolbox.office);
                root.build_view();

                root.refresh(uri, toolbox.lsp_conn);
            }
            WorkGroup::Diff(diff) => todo!(),

            _ => (),
        }
    }

    pub fn switch_branch(&mut self, toolbox: ToolBox, uri: Uri, branch: String) {
        match self {
            WorkGroup::Root(root) => {
                let mut cmd = process::Command::new("git");
                cmd.args(&[
                    "-C",
                    &toolbox.office.repo.workdir().unwrap().to_string_lossy(),
                    "switch",
                    &branch,
                ]);

                let conn = toolbox.lsp_conn.clone();
                let url = uri.clone();
                spawn(move || {
                    let mut git = match cmd.spawn() {
                        Ok(git) => git,
                        Err(_) => return,
                    };
                    match git.wait() {
                        Ok(e) if e.success() => {
                            conn.send(Kind::Other(app::Command::Reload { uri }.into()));
                        }
                        _ => (),
                    }
                });
                // Nasty shit going on here, you need to send this action so the reload happen
                root.refresh(url, toolbox.lsp_conn);
            }
            WorkGroup::Diff(diff) => (),

            _ => (),
        }
    }

    pub fn push_remote(&mut self, toolbox: ToolBox, uri: Uri, remote_id: usize, refspec: String) {
        match self {
            WorkGroup::Root(root) => {
                //let config = toolbox.office.repo.config().unwrap();
                let remote_name = root.remote[remote_id].name.clone();
                let repo_path = toolbox.office.repo.workdir().unwrap().to_path_buf();
                //let head_branch = root.head_branch.clone();
                let sender = toolbox.lsp_conn.clone();

                spawn(move || {
                    let pack_sender = sender;
                    let transfer_sender = pack_sender.clone();
                    let ending_sender = pack_sender.clone();
                    let error_sender = pack_sender.clone();

                    let pack_uri = uri;
                    let transfer_uri = pack_uri.clone();
                    let ending_uri = pack_uri.clone();
                    let error_uri = pack_uri.clone();
                    //let uri = uri.clone();
                    let repo = Repository::open(&repo_path).unwrap();
                    let config = repo.config().unwrap();
                    let mut remote = repo.find_remote(&remote_name).unwrap();
                    let mut callback = RemoteCallbacks::new();
                    callback.credentials(|url, username, allowed| {
                        if allowed.contains(git2::CredentialType::USER_PASS_PLAINTEXT) {
                            return git2::Cred::credential_helper(&config, url, username);
                        }

                        if allowed.contains(git2::CredentialType::SSH_KEY) {
                            return git2::Cred::ssh_key_from_agent(username.unwrap_or("git"));
                        }

                        git2::Cred::default()
                    });
                    callback.pack_progress(move |stage, current, total| {
                        let percentage = if total > 0 { current * 100 / total } else { 0 };
                        //let uri = uri.clone();
                        pack_sender.send(Kind::Other(MaAction::GitPushProgress {
                            uri: pack_uri.clone(),
                            remote_id,
                            progress: GitPush::Packing { percentage, stage },
                        }));
                        //sender.send(msg)
                    });
                    callback.push_transfer_progress(move |current, total, _bytes| {
                        let percentage = if total > 0 { current * 100 / total } else { 0 };
                        transfer_sender.send(Kind::Other(MaAction::GitPushProgress {
                            uri: transfer_uri.clone(),
                            remote_id,
                            progress: GitPush::Transfer { percentage },
                        }));
                    });
                    callback.push_update_reference(move |_name, message| {
                        if let Some(message) = message {
                            error_sender.send(Kind::Other(MaAction::GitPushProgress {
                                uri: error_uri.clone(),
                                remote_id,
                                progress: GitPush::Error {
                                    message: message.into(),
                                },
                            }));
                        }
                        Ok(())
                    });
                    let mut options = PushOptions::new();
                    options.remote_callbacks(callback);
                    //let refspec = format!("refs/heads/{0}:refs/heads/{0}", &head_branch);

                    if let Err(push) = remote.push(&[refspec], Some(&mut options)) {
                        eprintln!("{}", push.to_string());
                    }
                    ending_sender.send(Kind::Other(MaAction::GitPushProgress {
                        uri: ending_uri,
                        remote_id,
                        progress: GitPush::Done,
                    }));
                });
            }
            _ => (),
        }
    }

    pub fn merge_branch(&mut self, toolbox: ToolBox, uri: Uri, branch_id: usize) {
        match self {
            WorkGroup::Root(root) => {
                let mut ours_branch = toolbox
                    .office
                    .repo
                    .find_branch(&root.branch[branch_id].name, BranchType::Local)
                    .unwrap();
                let ours = ours_branch.get().peel_to_commit().unwrap();

                let theirs_branch = toolbox
                    .office
                    .repo
                    .find_branch(&root.head_branch, BranchType::Local)
                    .unwrap();
                let theirs_ref = theirs_branch.get();
                let theirs = theirs_ref.peel_to_commit().unwrap();

                let ancestor_oid = toolbox
                    .office
                    .repo
                    .merge_base(ours.id(), theirs.id())
                    .unwrap();
                let ancestor = toolbox.office.repo.find_commit(ancestor_oid).unwrap();

                let ancestor_tree = ancestor.tree().unwrap();
                let ours_tree = ours.tree().unwrap();
                let theirs_tree = theirs.tree().unwrap();
                //create the index
                let mut index = toolbox
                    .office
                    .repo
                    .merge_trees(&ancestor_tree, &ours_tree, &theirs_tree, None)
                    .unwrap();
                if index.has_conflicts() {
                    //index.conflicts();
                    let url = MergeConflict::build(index, (&ours, &theirs, &ancestor), &toolbox);
                    Connection::combo_req(
                        [(
                            ShowDocument::METHOD,
                            to_value(ShowDocumentParams {
                                uri: url,
                                external: None,
                                take_focus: Some(true),
                                selection: None,
                            })
                            .unwrap(),
                        )],
                        toolbox.lsp_conn,
                    );
                    //toolbox.lsp_conn.send(Kind::Main())
                    return;
                }

                //
                let tree_oid = index.write_tree_to(&toolbox.office.repo).unwrap();
                let merged_tree = toolbox.office.repo.find_tree(tree_oid).unwrap();
                let signature = toolbox.office.repo.signature().unwrap();
                let commit_oid = toolbox
                    .office
                    .repo
                    .commit(
                        None,
                        &signature,
                        &signature,
                        &format!(
                            "Merge branch '{}' into '{}'",
                            &root.head_branch, &root.branch[branch_id].name
                        ),
                        &merged_tree,
                        &[&ours, &theirs],
                    )
                    .unwrap();

                //move the ours to new commit
                ours_branch.get_mut().set_target(commit_oid, "Merge branch");
                toolbox.lsp_conn.send(Kind::Other(MaAction::Command {
                    command: app::Command::Reload { uri },
                }));
                //toolbox.office.repo.commit(update_ref, author, committer, message, tree, parents)
            }
            WorkGroup::Diff(diff) => (),

            _ => (),
        }
    }

    pub fn reload(&mut self, toolbox: ToolBox, uri: Uri) {
        match self {
            WorkGroup::Root(root) => {
                root.fill_root(toolbox.office);
                root.build_view();
                root.refresh(uri, toolbox.lsp_conn);
            }
            WorkGroup::Diff(diff) => (),

            _ => (),
        }
    }

    pub fn change_root_mode(&mut self, toolbox: ToolBox, uri: Uri, root_mode: RootMode) {
        match self {
            WorkGroup::Root(root) => {
                root.mode = root_mode;
                match &root.mode {
                    RootMode::Dashboard(_) => {
                        //root.mode = ro
                        toolbox.lsp_conn.send(Kind::Other(MaAction::Command {
                            command: app::Command::Reload { uri },
                        }));
                        return;
                    }
                    RootMode::CommitInput | RootMode::TagInput { .. } | RootMode::RemoteInput => {
                        toolbox.lsp_conn.send(Kind::Other(MaAction::FillContent {
                            url: uri,
                            content: "\n\n".into(),
                            range: Range::new(Position::new(0, 0), Position::new(1000, 0)),
                        }));
                    }
                    RootMode::BranchInput => (),
                }
            }
            WorkGroup::Diff(diff) => (),

            _ => (),
        }
    }

    pub fn git_push_progress(
        &mut self,
        remote_id: usize,
        progress: GitPush,
        lsp_conn: &Sender<Kind<Message, MaAction>>,
    ) {
        match self {
            WorkGroup::Root(root) => {
                let remote = &mut root.remote[remote_id];
                remote.activity = RemoteActivity::Push(progress);
                lsp_conn.send(Kind::Main(
                    lsp_server::Request {
                        id: RequestId::from(1),
                        method: InlayHintRefreshRequest::METHOD.into(),
                        params: to_value(()).unwrap(),
                    }
                    .into(),
                ));
            }
            WorkGroup::Diff(diff) => (),

            _ => (),
        }
    }

    pub fn remove_tag(&mut self, tag_id: usize, uri: Uri, toolbox: ToolBox) {
        match self {
            WorkGroup::Root(root) => {
                let tag = &root.tag[tag_id];
                if let Err(tag_delete) = toolbox.office.repo.tag_delete(tag) {
                    eprintln!("{}", tag_delete.to_string());
                    return;
                }
                toolbox.lsp_conn.send(Kind::Other(MaAction::Command {
                    command: app::Command::Reload { uri },
                }));
            }
            _ => (),
        }
    }

    pub fn open_tree(&mut self, oid_id: usize, toolbox: ToolBox) {
        let oid = match self {
            WorkGroup::Root(root) => root.commits[oid_id],
            WorkGroup::BranchList(branch) => branch.commit[oid_id],
            _ => return,
        };

        let ti = match TreeIndex::new(oid, &toolbox.office) {
            Some(ti) => ti,
            None => return,
        };
        let location = toolbox
            .office
            .repo
            .path()
            .to_path_buf()
            .join(App::NAME)
            .join(oid.to_string())
            .join(TreeIndex::NAME);
        //eprintln!("{location}");
        fs::create_dir_all(&location.parent().unwrap());
        if let Err(e) = fs::write(&location, ti.format()) {
            eprintln!("{}", e.to_string());
        }
        let url = name_to_url(&location).unwrap();
        toolbox
            .lsp_conn
            .send(Kind::Other(MaAction::RegisterWorkgroup {
                key: url.clone(),
                workgroup: WorkGroup::TreeIndex(ti),
                office_id: toolbox.office.o_id,
            }));
        Connection::combo_req(
            [(
                ShowDocument::METHOD,
                to_value(ShowDocumentParams {
                    uri: url,
                    external: None,
                    take_focus: Some(true),
                    selection: None,
                })
                .unwrap(),
            )],
            toolbox.lsp_conn,
        );
        //toolbox.lsp_conn.send(K))
    }
}

pub struct Diff {
    pub view: Container<DiffView>,
    pub diff_file: Container<PathBuf>,
    pub diff_dir: PathBuf,
    pub oid: Oid,
    pub parent_oid: Oid,
}

pub type Length = usize;

pub enum DiffView {
    LineBreak,
    //Padding,
    Author {
        username: Length,
        email: Length,
    },
    Date {
        date: Length,
    },
    MessageLine(Length),
    OldFile {
        from_file: usize,
    },
    //    old: Option<PathBuf>,
    //},
    NewFile {
        from_file: usize,
    },
    HunkHeader {
        from_file: usize,
        length: Length,
    },
    Parent {
        oid: Oid,
    },
    Current {
        oid: Oid,
    },
    HunkLine {
        from_diff_file: usize,
        line: u32,
        //content: Length,
    },
    OldLine {
        //content: Length,
        line: u32,
        from_diff_file: usize,
    },
}

impl Diff {
    const DATE_LABEL: &str = "Date  : ";
    const AUTHOR_LABEL: &str = "Author: ";
    const MESSAGE_PADDING: &str = "        ";

    pub fn new(office: &Office, oid: Oid) -> Self {
        Self {
            view: Container::new(),
            diff_file: Container::new(),
            diff_dir: Self::build_commit_dir(office, oid),
            oid,
            parent_oid: Oid::ZERO_SHA1,
        }
    }

    fn build_commit_dir(office: &Office, oid: Oid) -> PathBuf {
        office.repo.path().join(App::NAME).join(oid.to_string())
    }

    fn build_old_file(office: &Office, path: &Path, oid: Oid) -> Option<String> {
        let commit = match office.repo.find_commit(oid) {
            Ok(commmit) => commmit,
            Err(_) => return None,
        };
        let tree = commit.tree().unwrap();
        let entry = match tree.get_path(path) {
            Ok(tree_entry) => tree_entry,
            Err(_) => return None,
        };
        if entry.kind() != Some(git2::ObjectType::Blob) {
            return None;
        }
        let blob = match office.repo.find_blob(entry.id()) {
            Ok(blob) => blob,
            Err(_) => return None,
        };
        Some(String::from_utf8_lossy(blob.content()).into())
    }

    fn write_old_file(&self, content: &str, path: &Path) -> PathBuf {
        let location = self.diff_dir.join(path);
        fs::create_dir_all(location.parent().unwrap());
        fs::write(&location, content);
        location
    }

    pub fn build_diff(&mut self, office: &Office, commit: &Commit) -> String {
        let diff_group = self;
        let mut format = String::new();
        //let commit = office.repo.find_commit(oid).unwrap();
        let author_signature = commit.author();
        let author_name = author_signature.name().unwrap_or_default();
        let author_email = author_signature.email().unwrap_or_default();
        let author_date = util::format_git_time(author_signature.when()).unwrap_or_default();

        let author_content = format!("{}{} {}\n", Diff::AUTHOR_LABEL, author_name, author_email);
        format.push_str(&author_content);
        diff_group.view.push(DiffView::Author {
            username: author_name.len(),
            email: author_email.len(),
        });

        let date_content = format!("{}{}\n", Diff::DATE_LABEL, &author_date);
        format.push_str(&date_content);
        diff_group.view.push(DiffView::Date {
            date: author_date.len(),
        });

        format.push_str("\n");
        diff_group.view.push(DiffView::LineBreak);

        commit.message().map(|message| {
            message.lines().for_each(|line| {
                diff_group.view.push(DiffView::MessageLine(line.len()));
                format.push_str(&format!("{}{}\n", Diff::MESSAGE_PADDING, line));
            });
        });
        let current_tree = commit.tree().ok();
        //office.repo.diff_tree_to_index(old_tree, index, opts)
        format.push_str("\n");
        diff_group.view.push(DiffView::LineBreak);

        let diff = match commit.parent_count() {
            0 => {
                office
                    .repo
                    .diff_tree_to_tree(None, current_tree.as_ref(), None)
                    .ok()
                //None
            }
            1 => {
                let parent_oid = commit.parent(0).unwrap().id();
                let parent_tree = office.repo.find_commit(parent_oid).unwrap().tree().ok();
                format.push_str(&format!("- {}\n", parent_oid.to_string()));
                diff_group.view.push(DiffView::Parent { oid: parent_oid });
                diff_group.parent_oid = parent_oid;
                format.push_str(&format!("+ {}\n", commit.id().to_string()));
                diff_group.view.push(DiffView::Current { oid: commit.id() });

                office
                    .repo
                    .diff_tree_to_tree(parent_tree.as_ref(), current_tree.as_ref(), None)
                    .ok()
                //diff_group.view.push(DiffView::Parent { oid: commit. });
            }
            _ => {
                for parent in commit.parents() {
                    format.push_str(&format!("- {}\n", parent.id().to_string()));
                    diff_group.view.push(DiffView::Parent { oid: parent.id() });
                }

                None
            }
        };

        diff.map(|diff| {
            format.push_str("\n");
            diff_group.view.push(DiffView::LineBreak);

            Self::fill_view(
                &diff,
                &mut diff_group.diff_file,
                &mut diff_group.view,
                &mut format,
            );
        });
        format
    }

    pub fn fill_view(
        diff: &git2::Diff,
        diff_file: &mut Container<PathBuf>,
        view: &mut Container<DiffView>,
        format: &mut String,
    ) {
        let mut new_file_id = Oid::ZERO_SHA1;
        let mut old_file_id = Oid::ZERO_SHA1;
        let mut from_file = 0usize;
        let mut hunk_id = (0u32, 0u32);
        let mut new_line = 0u32;
        let mut old_line = 0u32;

        diff.print(git2::DiffFormat::Patch, |delta, hunk, line| {
            let new_file = delta.new_file();
            let old_file = delta.old_file();
            let new_delta = new_file.id() != new_file_id || old_file.id() != old_file_id;

            if new_delta {
                new_file_id = new_file.id();
                old_file_id = old_file.id();
                hunk_id = (0, 0);

                match (old_file.path(), new_file.path()) {
                    (None, Some(new)) => {
                        from_file = diff_file.add(new.to_path_buf());
                        view.push(DiffView::LineBreak);
                        view.push(DiffView::NewFile { from_file });
                        let content = format!("--- /dev/null\n+++ {}\n", new.to_string_lossy());
                        format.push_str(&content);
                    }
                    (Some(old), None) => {
                        from_file = diff_file.add(old.to_path_buf());
                        view.push(DiffView::OldFile { from_file });
                        view.push(DiffView::LineBreak);
                        let content = format!("--- {}\n+++ /dev/null\n", old.to_string_lossy());
                        format.push_str(&content);
                    }
                    (Some(old), Some(new)) => {
                        from_file = diff_file.add(new.to_path_buf());

                        view.push(DiffView::OldFile { from_file });
                        view.push(DiffView::NewFile { from_file });
                        let content = format!(
                            "--- {}\n+++ {}\n",
                            old.to_string_lossy(),
                            new.to_string_lossy()
                        );
                        format.push_str(&content);
                    }
                    _ => (),
                }
            }
            // @SUBJECT
            match hunk {
                Some(hunk) if hunk_id != (hunk.new_start(), hunk.old_start()) => {
                    //let a = hunk.header() == hunk.header();
                    hunk_id = (hunk.new_start(), hunk.old_start());
                    new_line = hunk.new_start() - 1;
                    old_line = hunk.old_start() - 1;
                    let header = format!(
                        "@@ -{},{} +{},{} @@\n",
                        hunk.old_start(),
                        hunk.old_lines(),
                        hunk.new_start(),
                        hunk.new_lines()
                    );
                    view.push(DiffView::HunkHeader {
                        from_file,
                        length: header.len(),
                    });
                    format.push_str(&header);
                }
                Some(_) => match line.origin() {
                    ' ' => {
                        view.push(DiffView::HunkLine {
                            from_diff_file: from_file,
                            line: new_line,
                        });
                        format.push_str(&format!(
                            "{} {}",
                            line.origin(),
                            String::from_utf8_lossy(line.content())
                        ));
                        new_line += 1;
                        old_line += 1;
                    }
                    '+' => {
                        view.push(DiffView::HunkLine {
                            from_diff_file: from_file,
                            line: new_line,
                        });
                        format.push_str(&format!(
                            "{} {}",
                            line.origin(),
                            String::from_utf8_lossy(line.content())
                        ));
                        new_line += 1;
                    }
                    '-' => {
                        view.push(DiffView::OldLine {
                            from_diff_file: from_file,
                            line: old_line, //content: line.content().len(),
                        });
                        format.push_str(&format!(
                            "{} {}",
                            line.origin(),
                            String::from_utf8_lossy(line.content())
                        ));
                        old_line += 1;
                    }
                    _ => {}
                },
                None => (),
            }
            true
        });
        //});
    }

    pub fn write_diff(&self, format: &str) -> PathBuf {
        fs::create_dir_all(&self.diff_dir);
        let location = self.diff_dir.join("commit.diff");
        if let Err(e) = fs::write(&location, &format) {
            eprintln!("{}", e.to_string());
            //return;
        }
        location
    }
}

impl Diff {
    fn inlay_hint(
        &self,
        (start_line, end_line): (u32, u32),
        office: &Office,
        ret: &mut Vec<InlayHint>,
    ) {
        for i in start_line..end_line {
            match &self.view[i as usize] {
                DiffView::LineBreak => (),
                DiffView::Author { username, email } => (),
                DiffView::Date { date } => (),
                DiffView::MessageLine(_) => (),
                DiffView::OldFile { .. } => (),
                DiffView::NewFile { from_file } => (),
                DiffView::HunkHeader { from_file, length } => {
                    ret.push(create_inlay_hint(
                        i,
                        *length as u32,
                        format!(" * {}", self.diff_file[from_file].to_string_lossy()),
                    ));
                }
                DiffView::Parent { oid } => (),
                DiffView::Current { oid } => (),
                DiffView::HunkLine {
                    from_diff_file,
                    line,
                } => (),
                DiffView::OldLine {
                    from_diff_file,
                    line,
                } => (),
            }
        }
    }

    fn goto_definition(
        &self,
        toolbox: &ToolBox,
        (id, params): (RequestId, TextDocumentPositionParams),
    ) {
        match &self.view[params.position.line as usize] {
            DiffView::LineBreak => (),
            DiffView::Author { username, email } => (),
            DiffView::Date { date } => (),
            DiffView::MessageLine(_) => (),
            DiffView::OldFile { from_file } => {
                let old_file = match Self::build_old_file(
                    toolbox.office,
                    &self.diff_file[from_file],
                    self.parent_oid,
                ) {
                    Some(old_file) => old_file,
                    None => return,
                };
                let location = Self::build_commit_dir(toolbox.office, self.parent_oid)
                    .join(&self.diff_file[from_file]);
                fs::create_dir_all(location.parent().unwrap());
                fs::write(&location, old_file);
                let response = GotoDefinitionResponse::Scalar(Location::new(
                    name_to_url(&location).unwrap(),
                    Range {
                        start: Position::new(0, 0),
                        ..Default::default()
                    },
                ));
                toolbox.lsp_conn.send(Kind::Main(
                    Response {
                        id,
                        response_result: Ok(to_value(response).unwrap()),
                    }
                    .into(),
                ));
            }
            DiffView::NewFile { from_file } => {
                let path = &self.diff_file[from_file];
                let content = match Self::build_old_file(toolbox.office, path, self.oid) {
                    Some(old_file) => old_file,
                    None => return,
                };
                let location = Self::build_commit_dir(toolbox.office, self.oid).join(path);
                fs::create_dir_all(location.parent().unwrap());
                fs::write(&location, content);
                let response = GotoDefinitionResponse::Scalar(Location::new(
                    name_to_url(&location).unwrap(),
                    Range {
                        start: Position::new(0, 0),
                        ..Default::default()
                    },
                ));
                toolbox.lsp_conn.send(Kind::Main(
                    Response {
                        id,
                        response_result: Ok(to_value(response).unwrap()),
                    }
                    .into(),
                ));
            }
            DiffView::HunkHeader { from_file, length } => (),
            DiffView::Parent { oid } => {
                toolbox.lsp_conn.send(Kind::Other(MaAction::OpenDiff {
                    uri: params.text_document.uri,
                    oid: *oid,
                }));
            }
            DiffView::Current { oid } => (),
            DiffView::HunkLine {
                from_diff_file,
                line,
            } => {
                let path = &self.diff_file[from_diff_file];
                let content = match Self::build_old_file(toolbox.office, path, self.oid) {
                    Some(content) => content,
                    None => return,
                };
                let location = self.write_old_file(&content, path);
                let response = GotoDefinitionResponse::Scalar(Location::new(
                    name_to_url(&location).unwrap(),
                    Range {
                        start: Position::new(*line, params.position.character),
                        ..Default::default()
                    },
                ));
                toolbox.lsp_conn.send(Kind::Main(
                    Response {
                        id,
                        response_result: Ok(to_value(response).unwrap()),
                    }
                    .into(),
                ));
            }
            DiffView::OldLine {
                from_diff_file,
                line,
            } => {
                let path = &self.diff_file[from_diff_file];
                let content = match Self::build_old_file(toolbox.office, path, self.parent_oid) {
                    Some(content) => content,
                    None => return,
                };
                let location = self.write_old_file(&content, path);
                let response = GotoDefinitionResponse::Scalar(Location::new(
                    name_to_url(&location).unwrap(),
                    Range {
                        start: Position::new(*line, params.position.character),
                        ..Default::default()
                    },
                ));
                toolbox.lsp_conn.send(Kind::Main(
                    Response {
                        id,
                        response_result: Ok(to_value(response).unwrap()),
                    }
                    .into(),
                ));
            }
        }
    }
}

pub struct MergeConflict {
    view: Container<ConflictView>,
    format: String,
}

impl MergeConflict {
    fn new() -> Self {
        Self {
            view: Container::new(),
            format: String::new(),
        }
    }

    fn build(
        index: Index,
        (ours, theirs, ancestor_commit): (&Commit, &Commit, &Commit),
        toolbox: &ToolBox,
    ) -> Uri {
        let mut mc = Self::new();
        mc.view.push(ConflictView::CommitOid {
            oid: ancestor_commit.id(),
        });
        mc.format
            .push_str(&format!("^ {}\n", ancestor_commit.id().to_string()));

        mc.view.push(ConflictView::CommitOid { oid: ours.id() });
        mc.format
            .push_str(&format!("< {}\n", ours.id().to_string()));

        mc.view.push(ConflictView::CommitOid { oid: theirs.id() });
        mc.format
            .push_str(&format!("> {}\n", theirs.id().to_string()));
        //index.path()
        for conf in index.conflicts().unwrap() {
            let conflict = match conf {
                Ok(conf) => conf,
                Err(_) => continue,
            };

            mc.view.push(ConflictView::LineBreak);
            mc.format.push_str("\n");

            match (conflict.ancestor, conflict.our, conflict.their) {
                (Some(ancestor), Some(our), Some(their)) => {
                    let anc_path =
                        PathBuf::from(String::from_utf8_lossy(&ancestor.path).to_string());
                    mc.format
                        .push_str(&format!("^ {}\n", anc_path.to_string_lossy()));
                    mc.view.push(ConflictView::ConflictHeader {
                        oid: ancestor_commit.id(),
                        path: anc_path,
                    });
                    let merge_result = toolbox
                        .office
                        .repo
                        .merge_file_from_index(&ancestor, &our, &their, None)
                        .unwrap();
                    for line in merge_result.content().split(|&b| b == b'\n') {
                        match line {
                            _ if line.starts_with(b"<<<<<<<") => {
                                let path =
                                    PathBuf::from(String::from_utf8_lossy(&our.path).to_string());
                                mc.format
                                    .push_str(&format!("<<<<<<< {}\n", path.to_string_lossy()));
                                mc.view.push(ConflictView::ConflictHeader {
                                    oid: ours.id(),
                                    path,
                                });
                            }
                            _ if line.starts_with(b">>>>>>>") => {
                                let path =
                                    PathBuf::from(String::from_utf8_lossy(&our.path).to_string());
                                mc.format
                                    .push_str(&format!(">>>>>>> {}\n", path.to_string_lossy()));
                                mc.view.push(ConflictView::ConflictHeader {
                                    oid: ours.id(),
                                    path,
                                });
                            }
                            _ => {
                                mc.view.push(ConflictView::ConflictLine);
                                mc.format
                                    .push_str(&format!("{}\n", String::from_utf8_lossy(line)));
                            }
                        }
                    }
                }
                (Some(ancestor), Some(our), None) => {
                    let anc_path =
                        PathBuf::from(String::from_utf8_lossy(&ancestor.path).to_string());
                    mc.format
                        .push_str(&format!("^ {}\n", anc_path.to_string_lossy()));
                    mc.view.push(ConflictView::ConflictHeader {
                        oid: ancestor_commit.id(),
                        path: anc_path,
                    });

                    let our_path = PathBuf::from(String::from_utf8_lossy(&our.path).to_string());
                    mc.format
                        .push_str(&format!("< {}\n", our_path.to_string_lossy()));
                    mc.view.push(ConflictView::ConflictHeader {
                        oid: ours.id(),
                        path: our_path,
                    });

                    mc.view.push(ConflictView::MissingFile);
                    mc.format.push_str("> ?\n");
                }
                (Some(ancestor), None, Some(their)) => {
                    let anc_path =
                        PathBuf::from(String::from_utf8_lossy(&ancestor.path).to_string());
                    mc.format
                        .push_str(&format!("^ {}\n", anc_path.to_string_lossy()));
                    mc.view.push(ConflictView::ConflictHeader {
                        oid: ancestor_commit.id(),
                        path: anc_path,
                    });

                    mc.view.push(ConflictView::MissingFile);
                    mc.format.push_str("< ?\n");

                    let their_path =
                        PathBuf::from(String::from_utf8_lossy(&their.path).to_string());
                    mc.format
                        .push_str(&format!("> {}\n", their_path.to_string_lossy()));
                    mc.view.push(ConflictView::ConflictHeader {
                        oid: theirs.id(),
                        path: their_path,
                    });
                }
                (None, Some(our), Some(their)) => {
                    mc.view.push(ConflictView::MissingFile);
                    mc.format.push_str("^ ?\n");

                    let our_path = PathBuf::from(String::from_utf8_lossy(&our.path).to_string());
                    mc.format
                        .push_str(&format!("< {}\n", our_path.to_string_lossy()));
                    mc.view.push(ConflictView::ConflictHeader {
                        oid: ours.id(),
                        path: our_path,
                    });

                    let their_path =
                        PathBuf::from(String::from_utf8_lossy(&their.path).to_string());
                    mc.format
                        .push_str(&format!("> {}\n", their_path.to_string_lossy()));
                    mc.view.push(ConflictView::ConflictHeader {
                        oid: theirs.id(),
                        path: their_path,
                    });
                }
                _ => (),
            }
        }

        let path = toolbox
            .office
            .repo
            .path()
            .to_path_buf()
            .join(App::NAME)
            .join(ours.id().to_string())
            .join("conflict.diff");
        fs::create_dir_all(&path.parent().unwrap());
        //let path =
        fs::write(&path, &mc.format);
        let url = name_to_url(&path).unwrap();
        toolbox
            .lsp_conn
            .send(Kind::Other(MaAction::RegisterWorkgroup {
                key: url.clone(),
                workgroup: WorkGroup::MergeConflict(mc),
                office_id: toolbox.office.o_id,
            }));
        url
    }
}

pub enum ConflictView {
    LineBreak,
    ConflictLine,
    ConflictHeader { oid: Oid, path: PathBuf },
    CommitOid { oid: Oid },
    MissingFile,
}

pub struct DiffIndex {
    pub view: Container<IndexView>,
    pub paths: Container<PathBuf>,
    //pub old_file: Container<PathBuf>,
    pub parent_oid: Oid,
    //pub filter: HashMap<PathBuf, HashMap<u32, bool>>,
}

impl DiffIndex {
    pub fn new(parent_oid: Oid) -> Self {
        Self {
            view: Container::new(),
            paths: Container::new(),
            //old_file: Container::new(),
            parent_oid,
            //       filter: HashMap::new(),
        }
    }

    pub fn build(&mut self, diff: &git2::Diff, filter: &mut HunkFilter) -> String {
        filter.clear();
        let mut format = String::new();

        let mut new_file_id = Oid::ZERO_SHA1;
        let mut old_file_id = Oid::ZERO_SHA1;
        let mut hunk_id = (0u32, 0u32);

        let mut from_file = 0usize;
        let mut from_old_file = 0usize;
        //let mut hunk_id = 0u32;
        //let mut hunk_line = 0u32;
        let mut new_line = 0u32;
        let mut old_line = 0u32;
        let mut current_delta = PathBuf::new();
        // @REFERENCE
        diff.print(git2::DiffFormat::Patch, |delta, hunk, line| {
            let new_file = delta.new_file();
            let old_file = delta.old_file();
            let new_delta = new_file.id() != new_file_id || old_file.id() != old_file_id;

            if new_delta {
                new_file_id = new_file.id();
                old_file_id = old_file.id();
                hunk_id = (0, 0);

                match (old_file.path(), new_file.path()) {
                    (None, Some(new)) => {
                        from_file = self.paths.add(new.to_path_buf());
                        current_delta = new.to_path_buf();
                        self.view.push(IndexView::LineBreak);
                        self.view.push(IndexView::NewFile { from_file });
                        let content = format!("--- /dev/null\n+++ {}\n", new.to_string_lossy());
                        format.push_str(&content);
                    }
                    (Some(old), None) => {
                        from_file = self.paths.add(old.to_path_buf());
                        current_delta = old.to_path_buf();
                        self.view.push(IndexView::OldFile { from_file });
                        self.view.push(IndexView::LineBreak);
                        let content = format!("--- {}\n+++ /dev/null\n", old.to_string_lossy());
                        format.push_str(&content);
                    }
                    (Some(old), Some(new)) => {
                        from_file = self.paths.add(new.to_path_buf());
                        //from_old_file = self.old_file.add(old.to_path_buf());
                        current_delta = new.to_path_buf();
                        self.view.push(IndexView::OldFile { from_file });
                        self.view.push(IndexView::NewFile { from_file });
                        let content = format!(
                            "--- {}\n+++ {}\n",
                            old.to_string_lossy(),
                            new.to_string_lossy()
                        );
                        format.push_str(&content);
                    }
                    _ => (),
                }
                filter.insert(current_delta.clone(), HashMap::new());
            }

            match hunk {
                Some(hunk) if hunk_id != (hunk.new_start(), hunk.old_start()) => {
                    hunk_id = (hunk.new_start(), hunk.old_start());
                    filter.get_mut(&current_delta).map(|filter| {
                        filter.insert(hunk_id, true);
                    });
                    new_line = hunk.new_start() - 1;
                    old_line = hunk.old_start() - 1;
                    let header = format!(
                        "@@ -{},{} +{},{} @@\n",
                        hunk.old_start(),
                        hunk.old_lines(),
                        hunk.new_start(),
                        hunk.new_lines()
                    );
                    self.view.push(IndexView::HunkHeader {
                        from_file,
                        hunk_id: hunk_id,
                        length: header.len(),
                    });
                    format.push_str(&header);
                }
                Some(_) => {
                    match line.origin() {
                        ' ' => {
                            //new_line = hunk_line;
                            self.view.push(IndexView::ContextLine {
                                from_file,
                                line: new_line,
                            });
                            format.push_str(&format!(
                                "{} {}",
                                line.origin(),
                                String::from_utf8_lossy(line.content())
                            ));
                            new_line += 1;
                            old_line += 1;
                            //forward()
                        }
                        '+' => {
                            //hunk_line += 1;
                            //hunk_line = new_line;
                            let content = format!(
                                "{} {}",
                                line.origin(),
                                String::from_utf8_lossy(line.content())
                            );
                            format.push_str(&content);

                            self.view.push(IndexView::NewLine {
                                from_file,
                                from_hunk_id: hunk_id,
                                line: new_line,
                                length: content.len(),
                            });
                            new_line += 1;
                        }
                        '-' => {
                            //hunk_line += 1;
                            let content = format!(
                                "{} {}",
                                line.origin(),
                                String::from_utf8_lossy(line.content())
                            );
                            self.view.push(IndexView::OldLine {
                                from_file,
                                from_hunk_id: hunk_id,
                                line: old_line,
                                length: content.len(),
                            });
                            format.push_str(&content);
                            old_line += 1;
                        }
                        _ => (),
                    }
                }
                None => (),
            }
            true
        });
        format
    }
}

pub enum IndexView {
    LineBreak,
    NewFile {
        from_file: usize,
    },
    HunkHeader {
        from_file: usize,
        hunk_id: HunkId,
        length: Length,
    },
    NewLine {
        from_file: usize,
        from_hunk_id: HunkId,
        line: u32,
        length: Length,
    },
    ContextLine {
        from_file: usize,
        line: u32,
    },
    OldFile {
        from_file: usize,
        //parent: Oid,
    },
    OldLine {
        from_file: usize,
        from_hunk_id: HunkId,
        line: u32,
        length: Length,
    },
}

impl DiffIndex {
    fn inlay_hint(&self, (start_line, end_line): (u32, u32), ret: &mut Vec<InlayHint>) {
        for line in start_line..end_line {
            match self.view[line as usize] {
                IndexView::LineBreak => (),
                IndexView::NewFile { from_file } => (),
                IndexView::HunkHeader {
                    from_file,
                    hunk_id,
                    length,
                } => {
                    ret.push(create_inlay_hint(
                        line,
                        length as u32,
                        format!(" * {}", &self.paths[from_file].to_string_lossy()),
                    ));
                }
                IndexView::NewLine {
                    from_file,
                    from_hunk_id,
                    line,
                    length,
                } => (),
                IndexView::ContextLine { from_file, line } => (),
                IndexView::OldFile { from_file } => (),
                IndexView::OldLine {
                    from_file,
                    from_hunk_id,
                    line,
                    length,
                } => (),
            }
        }
    }

    fn goto_definition(&self, mut toolbox: ToolBox, params: GotoDefinitionParams, id: RequestId) {
        let line = params.text_document_position_params.position.line as usize;
        match &self.view[line] {
            IndexView::LineBreak => (),
            IndexView::NewFile { from_file } => (),
            IndexView::HunkHeader {
                from_file,
                hunk_id,
                length: _,
            } => {
                let path = &self.paths[from_file];
                match toolbox.office.hunk_filter.get_mut(path) {
                    Some(hunk) => match hunk.get_mut(&hunk_id) {
                        Some(active) => {
                            *active = !*active;
                            toolbox.lsp_conn.send(Kind::Main(
                                lsp_server::Request {
                                    id: RequestId::from(1),
                                    method: SemanticTokensRefresh::METHOD.into(),
                                    params: ().into(),
                                }
                                .into(),
                            ));
                        }
                        None => return,
                    },
                    None => return,
                }
            }
            IndexView::NewLine {
                from_file,
                from_hunk_id,
                line,
                length,
            } => {
                let path = toolbox
                    .office
                    .repo
                    .workdir()
                    .unwrap()
                    .join(&self.paths[from_file]);
                let response = GotoDefinitionResponse::Scalar(Location::new(
                    name_to_url(&path).unwrap(),
                    Range {
                        start: Position::new(*line, 0),
                        ..Default::default()
                    },
                ));
                toolbox.lsp_conn.send(Kind::Main(
                    Response {
                        id,
                        response_result: Ok(to_value(response).unwrap()),
                    }
                    .into(),
                ));
            }
            IndexView::ContextLine { from_file, line } => {
                let path = toolbox
                    .office
                    .repo
                    .workdir()
                    .unwrap()
                    .join(&self.paths[from_file]);
                let response = GotoDefinitionResponse::Scalar(Location::new(
                    name_to_url(&path).unwrap(),
                    Range {
                        start: Position::new(*line, 0),
                        ..Default::default()
                    },
                ));
                toolbox.lsp_conn.send(Kind::Main(
                    Response {
                        id,
                        response_result: Ok(to_value(response).unwrap()),
                    }
                    .into(),
                ));
            }
            IndexView::OldFile { from_file } => {
                let path = &self.paths[from_file];
                Diff::build_old_file(toolbox.office, path, self.parent_oid).map(|content| {
                    let dir = Diff::build_commit_dir(toolbox.office, self.parent_oid);

                    let file_path = dir.join(path);
                    fs::create_dir_all(&file_path.parent().unwrap());
                    fs::write(&file_path, content);
                    let response = GotoDefinitionResponse::Scalar(Location::new(
                        name_to_url(&file_path).unwrap(),
                        Range {
                            start: Position::new(0, 0),
                            ..Default::default()
                        },
                    ));
                    toolbox.lsp_conn.send(Kind::Main(
                        Response {
                            id,
                            response_result: Ok(to_value(response).unwrap()),
                        }
                        .into(),
                    ));
                });
            }
            IndexView::OldLine {
                from_file,
                from_hunk_id,
                line,
                length,
            } => {
                let path = &self.paths[from_file];
                Diff::build_old_file(toolbox.office, path, self.parent_oid).map(|content| {
                    let dir = Diff::build_commit_dir(toolbox.office, self.parent_oid);
                    let file_path = dir.join(path);

                    fs::create_dir_all(&file_path.parent().unwrap());
                    fs::write(&file_path, content);
                    let response = GotoDefinitionResponse::Scalar(Location::new(
                        name_to_url(&file_path).unwrap(),
                        Range {
                            start: Position::new(*line, 0),
                            ..Default::default()
                        },
                    ));
                    toolbox.lsp_conn.send(Kind::Main(
                        Response {
                            id,
                            response_result: Ok(to_value(response).unwrap()),
                        }
                        .into(),
                    ));
                });
            }
        }
    }

    fn semantic_token(&self, toolbox: &ToolBox, ret: &mut Vec<SemanticToken>) {
        let mut current_line_token = 0u32;
        let mut prev_line_token = 0u32;
        for (line, iv) in self.view.inner().iter().enumerate() {
            match iv {
                IndexView::LineBreak => (),
                IndexView::NewFile { from_file } => (),
                IndexView::HunkHeader {
                    from_file,
                    hunk_id,
                    length,
                } => {
                    let path = &self.paths[from_file];
                    match toolbox.office.hunk_filter.get(path) {
                        Some(hs) => match hs.get(hunk_id) {
                            Some(active) => {
                                if !*active {
                                    current_line_token = line as u32;
                                    let delta = current_line_token - prev_line_token;
                                    ret.push(create_semantic_token(
                                        delta,
                                        0u32,
                                        *length as u32,
                                        SemanticTokenList::COMMENT,
                                    ));
                                    prev_line_token = current_line_token;
                                }
                            }
                            None => {}
                        },
                        None => {}
                    }
                }
                IndexView::NewLine {
                    from_file,
                    from_hunk_id,
                    line: _,
                    length,
                }
                | IndexView::OldLine {
                    from_file,
                    from_hunk_id,
                    line: _,
                    length,
                } => {
                    let path = &self.paths[from_file];
                    match toolbox.office.hunk_filter.get(path) {
                        Some(hs) => match hs.get(from_hunk_id) {
                            Some(active) => {
                                if !*active {
                                    current_line_token = line as u32;
                                    let delta = current_line_token - prev_line_token;
                                    ret.push(create_semantic_token(
                                        delta,
                                        0u32,
                                        *length as u32,
                                        SemanticTokenList::COMMENT,
                                    ));
                                    prev_line_token = current_line_token;
                                }
                            }
                            None => {}
                        },
                        None => {}
                    }
                    //ret.push(create_semantic_token(delta_line, delta_start, length, token_type));
                }
                IndexView::ContextLine { from_file, line } => (),
                IndexView::OldFile { from_file } => (),
            }
        }
    }
}

pub struct BranchList {
    branch_name: String,
    commit: Container<Oid>,
    view: Container<BranchView>,
}

pub enum BranchView {
    LineBreak,
    Header,
    CommitHeader {
        oid: usize,
        commiter: Length,
        email: Length,
        date: Length,
    },
    MessageLine {
        from_oid: usize,
        length: Length,
    },
}

impl BranchList {
    pub fn new(branch: &str, office: &Office) -> Option<(Self, PathBuf, String)> {
        let br = match office.repo.find_branch(branch, BranchType::Local) {
            Ok(br) => br,
            Err(_) => return None,
        };
        let mut this = Self {
            branch_name: branch.into(),
            commit: Container::new(),
            view: Container::new(),
        };
        let branch_commit = br.get().peel_to_commit().unwrap();
        let mut revwalk = office.repo.revwalk().unwrap();
        revwalk.push(branch_commit.id());
        revwalk.set_sorting(Sort::TIME);
        for oid in revwalk {
            oid.map(|oid| {
                this.commit.push(oid);
            });
        }

        let format = this.format(office);
        let path = office
            .repo
            .path()
            .join(App::NAME)
            .join(format!("{}.md", this.branch_name));
        Some((this, path, format))
    }

    fn format(&mut self, office: &Office) -> String {
        let mut format = String::new();

        format.push_str(&format!("# {}\n\n", self.branch_name));
        self.view.push(BranchView::Header);
        self.view.push(BranchView::LineBreak);

        for (idx, oid) in self.commit.inner().iter().enumerate() {
            let commit = office.repo.find_commit(*oid).unwrap();
            let signature = commit.author();
            let commit_str = &oid.to_string()[0..HASH_LENGTH];
            let name = signature.name().unwrap_or_default();
            let email = signature.email().unwrap_or_default();
            let date = util::format_git_time(signature.when()).unwrap_or_default();

            self.view.push(BranchView::CommitHeader {
                oid: idx,
                commiter: name.len(),
                email: email.len(),
                date: date.len(),
            });

            format.push_str(&format!("{} {} {} {}\n", commit_str, name, email, date));

            let message = commit.message().unwrap_or_default().lines();
            for message_line in message {
                let message = format!("{message_line}\n");
                self.view.push(BranchView::MessageLine {
                    from_oid: idx,
                    length: message.len(),
                });
                format.push_str(&message);
            }
        }

        format
    }
}

impl BranchList {
    const HEADER_GUTTER: [&str; 2] = ["◯", "@"];
    const MESSAGE_GUTTER: &str = "│";
    fn goto_definition(&self, toolbox: &ToolBox, params: TextDocumentPositionParams) {
        match &self.view[params.position.line as usize] {
            BranchView::LineBreak => (),
            BranchView::Header => (),
            BranchView::CommitHeader {
                oid,
                commiter,
                email,
                date,
            } => {
                toolbox.lsp_conn.send(Kind::Other(MaAction::OpenDiff {
                    uri: params.text_document.uri,
                    oid: self.commit[oid],
                }));
            }
            BranchView::MessageLine { from_oid, length } => (),
        }
    }

    fn inlay_hint(&self, (start_line, end_line): (u32, u32), ret: &mut Vec<InlayHint>) {
        let lines = start_line..end_line;
        let mut gutter_line = 1;
        for line in lines {
            match self.view[line as usize] {
                BranchView::LineBreak => (),
                BranchView::Header => (),
                BranchView::CommitHeader { .. } => {
                    let gutter = Self::HEADER_GUTTER[gutter_line % 2];
                    gutter_line += 1;
                    ret.push(create_inlay_hint(line, 0, format!("{gutter} ")));
                    //commit_header_count +=
                }
                BranchView::MessageLine { from_oid, length } => {
                    ret.push(create_inlay_hint(
                        line,
                        0,
                        format!("{} ", Self::MESSAGE_GUTTER),
                    ));
                }
            }
        }
    }

    fn semantic_token(&self, toolbox: &ToolBox, ret: &mut Vec<SemanticToken>) {
        let mut current_line_token = 0u32;
        let mut prev_line_token = 0u32;
        for (line, bv) in self.view.inner().iter().enumerate() {
            match bv {
                BranchView::LineBreak => (),
                BranchView::Header => (),
                BranchView::CommitHeader {
                    oid,
                    commiter,
                    email,
                    date,
                } => {
                    current_line_token = line as u32;
                    let delta = current_line_token - prev_line_token;
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        HASH_LENGTH as u32,
                        SemanticTokenList::STRUCT,
                    ));
                    ret.push(create_semantic_token(
                        0u32,
                        (HASH_LENGTH + 1) as u32,
                        *commiter as u32,
                        SemanticTokenList::KEYWORD,
                    ));
                    ret.push(create_semantic_token(
                        0u32,
                        (commiter + 1) as u32,
                        *email as u32,
                        SemanticTokenList::COMMENT,
                    ));
                    //ret.push(create_semantic_token(0u32, (email + 1) as u32, *date as u32, SemanticTokenList::COMMENT));
                    prev_line_token = current_line_token;
                }
                BranchView::MessageLine { from_oid, length } => {
                    current_line_token = line as u32;
                    let delta = current_line_token - prev_line_token;
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        *length as u32,
                        SemanticTokenList::STRING,
                    ));
                    prev_line_token = current_line_token;
                }
            }
        }
    }

    fn code_action(&self, office: &Office, params: CodeActionParams, ret: &mut CodeActionResponse) {
        let line = params.range.start.line as usize;
        match &self.view[line] {
            BranchView::LineBreak => (),
            BranchView::Header => (),
            BranchView::CommitHeader {
                oid,
                commiter,
                email,
                date,
            } => {
                ret.push(CodeActionOrCommand::Command(Command {
                    title: "Open snapshot".into(),
                    command: MaAction::COMMAND.into(),
                    arguments: app::Command::OpenTree {
                        uri: params.text_document.uri,
                        oid_id: *oid,
                    }
                    .into(),
                }));
            }
            BranchView::MessageLine { from_oid, length } => (),
        }
    }
}

pub struct TreeIndex {
    oid: Oid,
    path: Container<PathBuf>,
    //view: Container<()>
}

impl TreeIndex {
    pub const NAME: &str = "tree.md";

    fn new(oid: Oid, office: &Office) -> Option<Self> {
        let commit = match office.repo.find_commit(oid) {
            Ok(commit) => commit,
            Err(_) => return None,
        };
        let mut path = Container::new();
        let tree = commit.tree().unwrap();
        tree.walk(git2::TreeWalkMode::PreOrder, |root, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                let p = format!("{}{}", root, entry.name().unwrap());
                path.push(PathBuf::from(p));
            }
            0
        });
        Some(Self { oid, path })
    }

    fn format(&self) -> String {
        let mut format = String::new();
        for path in self.path.inner() {
            format.push_str(&format!("{}\n", path.to_string_lossy()));
        }
        //eprintln!("{format}");
        format
    }
}

impl TreeIndex {
    fn goto_definition(&self, toolbox: ToolBox, params: GotoDefinitionParams, id: RequestId) {
        let path = match self
            .path
            .get(params.text_document_position_params.position.line as usize)
        {
            Some(path) => path,
            None => return,
        };
        let content = match Diff::build_old_file(toolbox.office, path, self.oid) {
            Some(content) => content,
            None => return,
        };
        let location = toolbox
            .office
            .repo
            .path()
            .join(App::NAME)
            .join(self.oid.to_string())
            .join(path);
        fs::create_dir_all(location.parent().unwrap());
        fs::write(&location, content);

        let response = GotoDefinitionResponse::Scalar(Location::new(
            name_to_url(&location).unwrap(),
            Range {
                start: Position::new(0, 0),
                ..Default::default()
            },
        ));
        toolbox.lsp_conn.send(Kind::Main(
            Response {
                id,
                response_result: Ok(to_value(response).unwrap()),
            }
            .into(),
        ));
        //toolbox.lsp_conn.send(Kind::Main(()))
    }

    fn semantic_token(&self, ret: &mut Vec<SemanticToken>) {
        let mut current_line_token = 0u32;
        let mut prev_line_token = 0u32;
        for (line, path) in self.path.inner().iter().enumerate() {
            current_line_token = line as u32;
            let delta = current_line_token - prev_line_token;
            ret.push(create_semantic_token(
                delta,
                0u32,
                path.to_string_lossy().len() as u32,
                SemanticTokenList::TYPE,
            ));
            //let mut current_char_token = 0u32;
            //let mut prev_char_token = 0u32;
            //let mut iter = path.iter().peekable();
            //let mut delta_start = 0u32;
            //let prev_len = 0u32;
            //while let Some(shard) = iter.next() {
            //    let length = shard.len() as u32;
            //    if !iter.peek().is_none() {
            //        ret.push(create_semantic_token(delta, delta_start, length, SemanticTokenList::FUNCTION));
            //        delta_start += length;
            //        //prev_len = length;
            //        //delta_start += 1;
            //        //ret.push(create_semantic_token(delta, delta_start, 1u32, SemanticTokenList::KEYWORD));
            //        //delta_start += 1;
            //    } else {
            //        ret.push(create_semantic_token(delta, delta_start, length, SemanticTokenList::TYPE));
            //    }
            //prev_char_token = current_char_token;
            //}
            prev_line_token = current_line_token;
        }
    }
}

pub struct TodoList {
    root: PathBuf,
    //searcher: Searcher,
    pub todo: Container<Todo>,
    pub view: Container<TodoView>,
}

pub enum TodoView {
    LineBreak,
    Header,
    Item(usize, usize),
}

impl TodoList {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            //searcher,
            todo: Container::new(),
            view: Container::new(),
        }
    }

    pub fn rebuild(&mut self) -> String {
        self.todo.inner_mut().clear();
        self.view.inner_mut().clear();
        self.build()
    }

    pub fn build(&mut self) -> String {
        let mut format = String::new();

        format.push_str(&self.root.to_string_lossy());
        self.view.push(TodoView::Header);

        format.push_str("\n");
        //self.view.push(TodoView::LineBreak);

        let walker = ignore::WalkBuilder::new(&self.root).build();
        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .build();
        let matcher = RegexMatcher::new(Todo::NEEDLE).unwrap();
        for entry in walker {
            entry.map(|entry| {
                if entry.file_type().unwrap().is_dir() {
                    return;
                }

                if entry.file_name() == "ma.md"
                    || entry.file_name() == "todo.md"
                    || entry.file_name() == "issue.md"
                {
                    return;
                }
                let path = entry.path().strip_prefix(&self.root).unwrap();
                let mut todo = Todo::new(path);
                searcher.search_path(&matcher, entry.path(), &mut todo);
                if !todo.is_empty() {
                    self.todo.push(todo);
                }
            });
        }

        for (todo_idx, todo) in self.todo.inner().iter().enumerate() {
            for (line_idx, line_kind) in todo.lines.inner().iter().enumerate() {
                match line_kind {
                    LineKind::List { content, .. } | LineKind::Desc { content, .. } => {
                        self.view.push(TodoView::Item(todo_idx, line_idx));

                        format.push_str(&format!("{content}\n"));
                    }
                    LineKind::Title { content, .. } | LineKind::Issue { content, .. } => {
                        format.push_str("\n");
                        self.view.push(TodoView::LineBreak);

                        self.view.push(TodoView::Item(todo_idx, line_idx));
                        format.push_str(&format!("{content}\n"));
                        //self.view.push(TodoView::Item((), ()));
                    }
                    LineKind::Anchor { location, needle } => {
                        self.view.push(TodoView::Item(todo_idx, line_idx));
                        if let Some(needle) = needle {
                            format.push_str(&format!("{}:{needle}\n", location.to_string_lossy()));
                        } else {
                            format.push_str(&format!("{}\n", location.to_string_lossy()));
                        }
                    }
                }
            }
        }
        format
    }
}

impl TodoList {
    fn goto_definition(&mut self, toolbox: ToolBox, id: RequestId, params: GotoDefinitionParams) {
        let line = params.text_document_position_params.position.line;
        let (from_todo, from_line) = match self.view[line as usize] {
            TodoView::LineBreak => return,
            TodoView::Header => return,
            TodoView::Item(from, line) => (from, line),
        };
        let todo = &self.todo[from_todo];

        match &todo.lines[from_line] {
            LineKind::List { content, line }
            | LineKind::Title { content, line }
            | LineKind::Issue { content, line }
            | LineKind::Desc { content, line } => {
                //eprintln!("{}", &toolbox.office.repo.workdir().unwrap().join(&todo.path).to_string_lossy());

                name_to_url(&toolbox.office.repo.workdir().unwrap().join(&todo.path)).map(|uri| {
                    let response = GotoDefinitionResponse::Scalar(Location::new(
                        uri,
                        Range {
                            start: Position::new(*line, 0),
                            ..Default::default()
                        },
                    ));
                    toolbox.lsp_conn.send(Kind::Main(
                        Response {
                            id,
                            response_result: Ok(to_value(response).unwrap()),
                        }
                        .into(),
                    ));
                });
            }

            LineKind::Anchor { location, needle } => {
                let abs_path = toolbox.office.repo.workdir().unwrap().join(location);
                let mut searcher = SearcherBuilder::new()
                    .binary_detection(BinaryDetection::quit(b'\x00'))
                    .build();
                name_to_url(&abs_path).map(|url| {
                    let response = match needle {
                        Some(needle) => {
                            let matcher = RegexMatcher::new(needle).unwrap();
                            let mut anchor = Anchor {
                                url,
                                response: None,
                            };
                            searcher.search_path(&matcher, &self.root.join(location), &mut anchor);
                            anchor.response
                        }
                        None => Some(GotoDefinitionResponse::Scalar(Location::new(
                            url,
                            Range {
                                start: Position::new(line, 0),
                                ..Default::default()
                            },
                        ))),
                    };

                    toolbox.lsp_conn.send(Kind::Main(
                        Response {
                            id,
                            response_result: Ok(to_value(response).unwrap()),
                        }
                        .into(),
                    ));
                });
            }
        }
    }

    fn semantic_token(&self, ret: &mut Vec<SemanticToken>) {
        let mut current_line_token = 0u32;
        let mut prev_line_token = 0u32;
        for (line, view) in self.view.inner().iter().enumerate() {
            let (todo, todo_line) = match view {
                TodoView::LineBreak => continue,
                TodoView::Header => continue,
                TodoView::Item(todo, todo_line) => (todo, todo_line),
            };
            let todo = &self.todo[todo];
            let todo_line = &todo.lines[todo_line];
            current_line_token = line as u32;
            let delta = current_line_token - prev_line_token;

            match todo_line {
                LineKind::Title { content, line } => {
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        content.len() as u32,
                        SemanticTokenList::STRUCT,
                    ));
                }
                LineKind::Desc { content, line } => {
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        content.len() as u32,
                        SemanticTokenList::STRING,
                    ));
                }
                LineKind::List { content, line } => {
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        content.len() as u32,
                        SemanticTokenList::NUMBER,
                    ));
                }
                LineKind::Anchor { location, .. } => {
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        location.to_string_lossy().len() as u32,
                        SemanticTokenList::NAMESPACE,
                    ));
                }
                LineKind::Issue { content, line } => {
                    ret.push(create_semantic_token(
                        delta,
                        0u32,
                        content.len() as u32,
                        SemanticTokenList::STRUCT,
                    ));
                }
            }
            prev_line_token = current_line_token;
        }
    }

    fn inlay_hint(&self, (start_line, end_line): (u32, u32), ret: &mut Vec<InlayHint>) {
        let mut list_count = 0;
        let mut label_inside_list = 0;
        const DESC_GUTTER: [&str; 2] = ["   ", "     "];
        for line in start_line..end_line {
            let (from_todo, from_line) = match &self.view[line as usize] {
                TodoView::LineBreak => {
                    //ret.push(create_inlay_hint(line, 0, "││"));
                    continue;
                }
                TodoView::Header => {
                    ret.push(create_inlay_hint(line, 0, "[] "));
                    continue;
                }
                TodoView::Item(from, line) => (from, line),
            };
            let todo = &self.todo[from_todo];
            let line_kind = &todo.lines[from_line];
            match line_kind {
                LineKind::Title { content, .. } => {
                    list_count = 0;
                    label_inside_list = 0;
                    ret.push(create_inlay_hint(line, 0, "[] "));
                    ret.push(create_inlay_hint(
                        line,
                        content.len() as u32,
                        format!(" * {}", todo.path.to_string_lossy()),
                    ));
                }
                LineKind::Issue { content, .. } => {
                    list_count = 0;
                    label_inside_list = 0;
                    ret.push(create_inlay_hint(line, 0, "!! "));
                    ret.push(create_inlay_hint(
                        line,
                        content.len() as u32,
                        format!(" * {}", todo.path.to_string_lossy()),
                    ));
                }
                LineKind::Desc { .. } => {
                    ret.push(create_inlay_hint(line, 0, DESC_GUTTER[label_inside_list]));
                }
                LineKind::List { .. } => {
                    list_count += 1;
                    label_inside_list = 1;
                    ret.push(create_inlay_hint(line, 0, format!("   {list_count} ")));
                }
                LineKind::Anchor { location, needle } => {
                    ret.push(create_inlay_hint(line, 0, "   "));
                }
            }
        }
    }
}

pub struct Todo {
    path: PathBuf,
    lines: Container<LineKind>,
}

struct TodoBuilder {
    path: PathBuf,
    path_id: usize,
}

pub enum LineKind {
    Title {
        content: String,
        line: u32,
    },
    Issue {
        content: String,
        line: u32,
    },
    Desc {
        content: String,
        line: u32,
    },
    List {
        content: String,
        line: u32,
    },
    Anchor {
        location: PathBuf,
        needle: Option<String>,
    },
}

pub struct Anchor {
    url: Uri,
    response: Option<GotoDefinitionResponse>,
}

impl Todo {
    pub const NEEDLE: &str = r#"(\[\]|\+|li|a|!!)\s*::"#;
    const TAG_TITLE: &str = "[]";
    const TAG_ISSUE: &str = "!!";
    const TAG_DESC: &str = "+";
    const TAG_LIST: &str = "li";
    const TAG_ANCHOR: &str = "a";
    const DELIMITER: &str = "::";

    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            lines: Container::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.inner().is_empty()
    }
}

impl Sink for Todo {
    type Error = io::Error;

    fn matched(
        &mut self,
        _searcher: &grep::searcher::Searcher,
        mat: &grep::searcher::SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let line = String::from_utf8_lossy(mat.bytes());
        let (prefix, content) = line.split_once(Self::DELIMITER).unwrap();
        let kind = prefix.trim();
        let line = mat.line_number().unwrap() as u32 - 1;
        match kind {
            _ if kind.contains(Self::TAG_TITLE) => {
                self.lines.push(LineKind::Title {
                    content: content.trim().to_string(),
                    line,
                });
            }
            _ if kind.contains(Self::TAG_ISSUE) => {
                self.lines.push(LineKind::Issue {
                    content: content.trim().to_string(),
                    line,
                });
            }
            _ if kind.contains(Self::TAG_DESC) => {
                self.lines.push(LineKind::Desc {
                    content: content.trim().to_string(),
                    line,
                });
            }
            _ if kind.contains(Self::TAG_LIST) => {
                self.lines.push(LineKind::List {
                    content: content.trim().to_string(),
                    line,
                });
            }
            _ if kind.contains(Self::TAG_ANCHOR) => {
                //let needle = None;
                let (location, needle) = match content.split_once(":") {
                    Some((path, needle)) => (
                        PathBuf::from(path.trim().to_string()),
                        Some(needle.trim().to_string()),
                    ),
                    None => (PathBuf::from(content.trim()), None),
                };
                self.lines.push(LineKind::Anchor { location, needle });
            }
            _ => (),
        }

        Ok(true)
    }
}

impl Sink for Anchor {
    type Error = io::Error;

    fn matched(
        &mut self,
        _searcher: &Searcher,
        mat: &grep::searcher::SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let line = (mat.line_number().unwrap() - 1) as u32;
        match &mut self.response {
            Some(GotoDefinitionResponse::Scalar(location)) => {
                let mut array = vec![location.clone()];
                array.push(Location {
                    uri: self.url.clone(),
                    range: Range {
                        start: Position::new(line, 0),
                        end: Position::default(),
                    },
                });
                self.response = Some(GotoDefinitionResponse::Array(array));
            }
            Some(GotoDefinitionResponse::Array(array)) => {
                array.push(Location {
                    uri: self.url.clone(),
                    range: Range {
                        start: Position::new(line, 0),
                        end: Position::default(),
                    },
                });
            }
            Some(GotoDefinitionResponse::Link(link)) => (),
            None => {
                self.response = Some(GotoDefinitionResponse::Scalar(Location {
                    uri: self.url.clone(),
                    range: Range {
                        start: Position::new(line, 0),
                        end: Position::default(),
                    },
                }));
            }
        }
        Ok(true)
    }
}
