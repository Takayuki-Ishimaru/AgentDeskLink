use crate::{digest_is_valid, directory, invalid, linked, read_metadata};
use oxc::allocator::Allocator;
use oxc::ast::ast::{
    Argument, CallExpression, ComputedMemberExpression, ExportAllDeclaration,
    ExportDefaultDeclaration, ExportNamedDeclaration, Expression, IdentifierReference,
    ImportDeclaration, ImportExpression, StaticMemberExpression,
};
use oxc::ast_visit::{walk, Visit};
use oxc::codegen::Codegen;
use oxc::parser::Parser;
use oxc::semantic::SemanticBuilder;
use oxc::span::SourceType;
use oxc::transformer::{Module, TransformOptions, Transformer};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// The one TypeScript file of the extension. Everything else lives in the sidecar.
pub const SHIM_SOURCE: &str = "src/extension/shim.cts";
pub(crate) const LOADER: &str = "dist/extension/extension.cjs";
pub(crate) const HOST_INDEX: &str = "dist/extension/host-assets.json";
pub(crate) const MAX_HOST_FILE: u64 = 2 * 1024 * 1024;

/// Hard size limit of the shim source (docs/NODE_FREE_DESIGN.md 3.1).
pub const SHIM_MAX_LINES: usize = 400;
/// The only modules the shim may load.
pub const SHIM_MODULES: &[&str] = &["node:child_process", "node:path", "vscode"];
/// Every `vscode.*` member the shim uses at run time, and nothing else. Adding
/// an entry widens what a compromised sidecar could reach: review it against
/// the method table of docs/EXTENSION_HOST_PROTOCOL.md first.
pub const SHIM_API: &[&str] = &[
    "vscode.ConfigurationTarget.Global",
    "vscode.ConfigurationTarget.Workspace",
    "vscode.EventEmitter",
    "vscode.McpStdioServerDefinition",
    "vscode.Uri.file",
    "vscode.Uri.joinPath",
    "vscode.commands.executeCommand",
    "vscode.commands.registerCommand",
    "vscode.env.language",
    "vscode.env.machineId",
    "vscode.env.remoteName",
    "vscode.extensions.all",
    "vscode.lm.registerMcpServerDefinitionProvider",
    "vscode.window.createOutputChannel",
    "vscode.window.registerWebviewViewProvider",
    "vscode.window.showErrorMessage",
    "vscode.window.showInformationMessage",
    "vscode.window.showOpenDialog",
    "vscode.window.showWarningMessage",
    "vscode.workspace.getConfiguration",
    "vscode.workspace.isTrusted",
    "vscode.workspace.onDidChangeConfiguration",
    "vscode.workspace.onDidChangeWorkspaceFolders",
    "vscode.workspace.onDidGrantWorkspaceTrust",
    "vscode.workspace.workspaceFolders",
];
/// The only VS Code commands the shim may execute (`host.run`).
pub const SHIM_COMMANDS: &[&str] = &[
    "agentdesklink.settings.focus",
    "workbench.action.openSettings",
    "workbench.action.reloadWindow",
    "workbench.extensions.installExtension",
];

pub(crate) type HostAssets = BTreeMap<String, String>;

/// The index names exactly the shim and its digest.
pub(crate) fn parse_host_index(bytes: &[u8]) -> io::Result<HostAssets> {
    let assets: HostAssets = serde_json::from_slice(bytes)
        .map_err(|error| invalid(format!("VS Code host asset index: {error}")))?;
    if assets.len() != 1 || !assets.get(LOADER).is_some_and(|digest| digest_is_valid(digest)) {
        return Err(invalid("invalid VS Code host asset index"));
    }
    Ok(assets)
}

pub(crate) fn read_host_index(root: &Path) -> io::Result<(Vec<u8>, HostAssets)> {
    match read_metadata(root, HOST_INDEX) {
        Ok(bytes) => {
            let assets = parse_host_index(&bytes)?;
            Ok((bytes, assets))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(invalid("missing VS Code host asset index"))
        }
        Err(error) => Err(error),
    }
}

/// What the shim loads and calls, read from its generated JavaScript.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ShimAudit {
    pub lines: usize,
    pub modules: BTreeSet<String>,
    pub api: BTreeSet<String>,
    pub commands: BTreeSet<String>,
}

#[derive(Default)]
struct Audit {
    modules: BTreeSet<String>,
    /// Longest `vscode.a.b` chain per use of the `vscode` binding, by position.
    chains: BTreeMap<u32, Vec<String>>,
    commands: BTreeSet<String>,
    vscode_uses: usize,
    require_uses: usize,
    problems: BTreeSet<String>,
}

fn vscode_chain<'b>(member: &'b StaticMemberExpression<'_>) -> Option<(u32, Vec<&'b str>)> {
    let name = member.property.name.as_str();
    match &member.object {
        Expression::Identifier(root) if root.name == "vscode" => {
            Some((root.span.start, vec![name]))
        }
        Expression::StaticMemberExpression(inner) => {
            let (root, mut chain) = vscode_chain(inner)?;
            if chain.len() < 2 {
                chain.push(name);
            }
            Some((root, chain))
        }
        _ => None,
    }
}

impl<'a> Visit<'a> for Audit {
    fn visit_import_expression(&mut self, expression: &ImportExpression<'a>) {
        self.problems.insert("dynamic import".to_owned());
        walk::walk_import_expression(self, expression);
    }

    fn visit_import_declaration(&mut self, declaration: &ImportDeclaration<'a>) {
        self.problems.insert("ECMAScript import".to_owned());
        walk::walk_import_declaration(self, declaration);
    }

    fn visit_export_named_declaration(&mut self, declaration: &ExportNamedDeclaration<'a>) {
        self.problems.insert("ECMAScript export".to_owned());
        walk::walk_export_named_declaration(self, declaration);
    }

    fn visit_export_default_declaration(&mut self, declaration: &ExportDefaultDeclaration<'a>) {
        self.problems.insert("ECMAScript export".to_owned());
        walk::walk_export_default_declaration(self, declaration);
    }

    fn visit_export_all_declaration(&mut self, declaration: &ExportAllDeclaration<'a>) {
        self.problems.insert("ECMAScript export".to_owned());
        walk::walk_export_all_declaration(self, declaration);
    }

    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        match identifier.name.as_str() {
            "vscode" => self.vscode_uses += 1,
            "require" => self.require_uses += 1,
            name @ ("eval" | "Function") => {
                self.problems.insert(format!("{name} is not allowed"));
            }
            _ => {}
        }
    }

    fn visit_computed_member_expression(&mut self, member: &ComputedMemberExpression<'a>) {
        let api = match &member.object {
            Expression::Identifier(root) => root.name == "vscode",
            Expression::StaticMemberExpression(inner) => vscode_chain(inner).is_some(),
            _ => false,
        };
        if api {
            self.problems
                .insert("computed access to the VS Code API".to_owned());
        }
        walk::walk_computed_member_expression(self, member);
    }

    fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
        if let Some((root, chain)) = vscode_chain(member) {
            let known = self.chains.entry(root).or_default();
            if chain.len() > known.len() {
                *known = chain.into_iter().map(str::to_owned).collect();
            }
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let literal = match call.arguments.first() {
            Some(Argument::StringLiteral(text)) => Some(text.value.as_str()),
            _ => None,
        };
        match &call.callee {
            Expression::Identifier(callee) if callee.name == "require" => {
                match literal.filter(|_| call.arguments.len() == 1) {
                    Some(module) => {
                        self.modules.insert(module.to_owned());
                    }
                    None => {
                        self.problems
                            .insert("require needs one literal module name".to_owned());
                    }
                }
            }
            Expression::StaticMemberExpression(member)
                if vscode_chain(member)
                    .is_some_and(|(_, chain)| chain == ["commands", "executeCommand"]) =>
            {
                match literal {
                    Some(command) => {
                        self.commands.insert(command.to_owned());
                    }
                    None => {
                        self.problems
                            .insert("executeCommand needs a literal command".to_owned());
                    }
                }
            }
            _ => {}
        }
        walk::walk_call_expression(self, call);
    }
}

fn refused(found: &BTreeSet<String>, allowed: &[&str], what: &str) -> io::Result<()> {
    let allowed: BTreeSet<String> = allowed.iter().map(|&name| name.to_owned()).collect();
    let extra: Vec<_> = found.difference(&allowed).cloned().collect();
    let unused: Vec<_> = allowed.difference(found).cloned().collect();
    if extra.is_empty() && unused.is_empty() {
        return Ok(());
    }
    Err(invalid(format!(
        "{SHIM_SOURCE}: {what} differ from the allowed table (not allowed: {extra:?}; listed but unused: {unused:?})"
    )))
}

/// Check generated shim JavaScript against the fixed limits: the modules it
/// loads, the `vscode.*` members it touches and the commands it executes must
/// equal the tables above, and it must not evaluate or import code dynamically.
fn audit_javascript(javascript: &str, lines: usize) -> io::Result<ShimAudit> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, javascript, SourceType::cjs()).parse();
    if let Some(error) = parsed.errors.first() {
        return Err(invalid(format!(
            "{SHIM_SOURCE}: generated JavaScript: {error}"
        )));
    }
    let mut audit = Audit::default();
    audit.visit_program(&parsed.program);
    let chained = audit.chains.len();
    if audit.vscode_uses != chained {
        audit
            .problems
            .insert("the VS Code API object is used other than as vscode.<member>".to_owned());
    }
    // Every use of `require` is a call with one literal name, and no module is loaded twice.
    if audit.require_uses != audit.modules.len() {
        audit
            .problems
            .insert("each module must be required exactly once, by name".to_owned());
    }
    if lines > SHIM_MAX_LINES {
        audit.problems.insert(format!(
            "{lines} lines exceed the limit of {SHIM_MAX_LINES}"
        ));
    }
    if !audit.problems.is_empty() {
        let problems: Vec<_> = audit.problems.into_iter().collect();
        return Err(invalid(format!("{SHIM_SOURCE}: {}", problems.join("; "))));
    }
    let api = audit
        .chains
        .into_values()
        .map(|chain| format!("vscode.{}", chain.join(".")))
        .collect();
    refused(&audit.modules, SHIM_MODULES, "loaded modules")?;
    refused(&api, SHIM_API, "VS Code API members")?;
    refused(&audit.commands, SHIM_COMMANDS, "executed commands")?;
    Ok(ShimAudit {
        lines,
        modules: audit.modules,
        api,
        commands: audit.commands,
    })
}

/// Strip the types of the CommonJS TypeScript shim. No bundling, no rewriting of imports.
fn transpile(text: &str) -> io::Result<String> {
    let allocator = Allocator::default();
    let kind = SourceType::from_path(SHIM_SOURCE).map_err(|error| invalid(error.to_string()))?;
    let parsed = Parser::new(&allocator, text, kind).parse();
    if let Some(error) = parsed.errors.first() {
        return Err(invalid(format!("{SHIM_SOURCE}: {error}")));
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program);
    if let Some(error) = semantic.errors.first() {
        return Err(invalid(format!("{SHIM_SOURCE}: {error}")));
    }
    let mut options = TransformOptions::default();
    options.env.module = Module::CommonJS;
    let result = Transformer::new(&allocator, Path::new(SHIM_SOURCE), &options)
        .build_with_scoping(semantic.semantic.into_scoping(), &mut program);
    if let Some(error) = result.errors.first() {
        return Err(invalid(format!("{SHIM_SOURCE}: {error}")));
    }
    Ok(Codegen::new().build(&program).code)
}

/// Transpile shim source text and check it against the shim limits.
pub fn compile_shim(text: &str) -> io::Result<(String, ShimAudit)> {
    let javascript = transpile(text)?;
    let audit = audit_javascript(&javascript, text.lines().count())?;
    Ok((javascript, audit))
}

fn write_asset(root: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let (parents, file) = name.rsplit_once('/').unwrap();
    let mut directory_path = root.to_path_buf();
    for part in parents.split('/') {
        directory_path.push(part);
        match fs::create_dir(&directory_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if directory(&directory_path, "extension output directory")? != directory_path {
            return Err(invalid(format!(
                "linked extension output directory: {parents}"
            )));
        }
    }
    let target = directory_path.join(file);
    match fs::symlink_metadata(&target) {
        Ok(meta) if linked(&meta) || !meta.is_file() => {
            return Err(invalid(format!("invalid extension output: {name}")));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut temporary = tempfile::NamedTempFile::new_in(&directory_path)?;
    temporary.write_all(bytes)?;
    temporary.persist(target).map_err(|failure| failure.error)?;
    Ok(())
}

/// Build the VS Code host entry from the shim alone, without npm or Node.js.
/// It writes `dist/extension/extension.cjs` and then the index with its digest.
pub fn build_extension(project: &Path) -> io::Result<()> {
    let root = directory(project, "project root")?;
    let bytes = read_metadata(&root, SHIM_SOURCE)?;
    let text =
        std::str::from_utf8(&bytes).map_err(|error| invalid(format!("{SHIM_SOURCE}: {error}")))?;
    let (javascript, _) = compile_shim(text)?;
    let index: HostAssets = [(
        LOADER.to_owned(),
        format!("{:x}", Sha256::digest(&javascript)),
    )]
    .into();
    let index = serde_json::to_vec(&index)?;
    write_asset(&root, LOADER, javascript.as_bytes())?;
    write_asset(&root, HOST_INDEX, &index)
}
