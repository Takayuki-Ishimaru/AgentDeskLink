//! Mechanical limits of the shim (`src/extension/shim.cts`), the only code of
//! the extension that runs inside VS Code and cannot be tested outside it
//! (docs/NODE_FREE_DESIGN.md 3.1). The build applies the same checks, so a
//! shim that breaks them cannot be packaged either.

use native_vsix::{
    compile_shim, SHIM_API, SHIM_COMMANDS, SHIM_MAX_LINES, SHIM_MODULES, SHIM_SOURCE,
};
use std::collections::BTreeSet;

const SHIM: &str = include_str!("../../../src/extension/shim.cts");
const EXPORT: &str = "export = { activate, deactivate };";

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|&name| name.to_owned()).collect()
}

/// The shim with `addition` placed before its export.
fn with(addition: &str) -> String {
    assert!(SHIM.contains(EXPORT));
    SHIM.replace(EXPORT, &format!("{addition}\n{EXPORT}"))
}

fn refusal(source: &str) -> String {
    compile_shim(source).unwrap_err().to_string()
}

#[test]
fn shim_stays_within_its_size_imports_and_api_table() {
    assert_eq!(SHIM_SOURCE, "src/extension/shim.cts");
    assert_eq!(SHIM_MAX_LINES, 400);
    let (javascript, audit) = compile_shim(SHIM).unwrap();
    assert_eq!(audit.lines, SHIM.lines().count());
    assert!(audit.lines <= SHIM_MAX_LINES, "{} lines", audit.lines);
    assert_eq!(audit.modules, set(SHIM_MODULES));
    assert_eq!(audit.api, set(SHIM_API));
    assert_eq!(audit.commands, set(SHIM_COMMANDS));

    // The tables themselves: three modules, four commands, and none of the
    // capabilities the design keeps out of the shim.
    assert_eq!(
        SHIM_MODULES,
        ["node:child_process", "node:path", "vscode"].as_slice()
    );
    assert_eq!(SHIM_COMMANDS.len(), 4);
    assert_eq!(SHIM_API.len(), 25);
    for excluded in [
        "secrets",
        "openExternal",
        "clipboard",
        "createStatusBarItem",
        "showQuickPick",
        "showInputBox",
        "createFileSystemWatcher",
        "workspace.fs",
        "openTextDocument",
        "applyEdit",
        "createTerminal",
        "tasks",
        "debug",
        "getCommands",
        "authentication",
    ] {
        assert!(
            !SHIM_API.iter().any(|member| member.contains(excluded)),
            "{excluded}"
        );
        assert!(
            !javascript.contains(&format!(".{excluded}")),
            "the shim mentions {excluded}"
        );
    }

    // The source loads its three modules in the CommonJS TypeScript form and
    // exports the two entry points VS Code calls; the output is plain CommonJS.
    let imports: Vec<&str> = SHIM
        .lines()
        .filter(|line| line.starts_with("import "))
        .collect();
    assert_eq!(
        imports,
        [
            "import vscode = require('vscode');",
            "import cp = require('node:child_process');",
            "import path = require('node:path');",
        ]
    );
    assert_eq!(SHIM.lines().last(), Some(EXPORT));
    assert!(javascript.starts_with("\"use strict\";\n"));
    assert_eq!(javascript.matches("require(").count(), 3);
    assert!(!javascript.contains("import"));
}

#[test]
fn shim_limits_refuse_each_way_out() {
    // Loading or evaluating other code.
    for (addition, reason) in [
        ("const fs = require('node:fs');", "loaded modules differ"),
        (
            "import fs = require('node:fs');\nvoid fs;",
            "loaded modules differ",
        ),
        (
            "const again = require('node:path');",
            "required exactly once",
        ),
        (
            "const pick = (name: string) => require(name);",
            "require needs one literal module name",
        ),
        ("const load = require;", "required exactly once"),
        (
            "const later = import('node:fs');",
            "dynamic import",
        ),
        ("eval('1');", "eval is not allowed"),
        (
            "const make = new Function('return 1');",
            "Function is not allowed",
        ),
    ] {
        let reason_found = refusal(&with(addition));
        assert!(reason_found.contains(reason), "{addition}: {reason_found}");
    }
    // ECMAScript module syntax, used or not, is not CommonJS.
    let used = format!("import * as os from 'node:os';\n{}", with("void os.EOL;"));
    assert!(refusal(&used).contains("ECMAScript import"));
    let unused = format!("import * as os from 'node:os';\n{SHIM}");
    assert!(refusal(&unused).contains("ECMAScript export"));
    assert!(refusal(&with("export const extra = 1;")).contains("ECMAScript export"));

    // Reaching VS Code API outside the table, or hiding which member is used.
    for (addition, reason) in [
        (
            "void vscode.env.openExternal(vscode.Uri.file('x'));",
            "not allowed: [\"vscode.env.openExternal\"]",
        ),
        (
            "void vscode.workspace.fs.readFile(vscode.Uri.file('x'));",
            "not allowed: [\"vscode.workspace.fs\"]",
        ),
        (
            "void vscode.commands.getCommands(true);",
            "not allowed: [\"vscode.commands.getCommands\"]",
        ),
        ("const api = vscode;", "other than as vscode.<member>"),
        ("const { window } = vscode;", "other than as vscode.<member>"),
        (
            "void vscode['env'];",
            "computed access to the VS Code API",
        ),
        (
            "void vscode.window['showQuickPick'];",
            "computed access to the VS Code API",
        ),
    ] {
        let reason_found = refusal(&with(addition));
        assert!(reason_found.contains(reason), "{addition}: {reason_found}");
    }

    // Executing a command that is not one of the named actions, or one chosen at run time.
    for (addition, reason) in [
        (
            "void vscode.commands.executeCommand('workbench.action.terminal.new');",
            "not allowed: [\"workbench.action.terminal.new\"]",
        ),
        (
            "const run = (id: string) => vscode.commands.executeCommand(id);",
            "executeCommand needs a literal command",
        ),
    ] {
        let reason_found = refusal(&with(addition));
        assert!(reason_found.contains(reason), "{addition}: {reason_found}");
    }

    // A table entry the shim no longer uses must be removed from the table.
    let unused = SHIM.replace("vscode.env.machineId", "''");
    assert!(refusal(&unused).contains("listed but unused: [\"vscode.env.machineId\"]"));

    // Size.
    let padding = "// padding\n".repeat(SHIM_MAX_LINES + 1 - SHIM.lines().count());
    let long = with(padding.trim_end());
    assert_eq!(long.lines().count(), SHIM_MAX_LINES + 1);
    assert!(refusal(&long).contains("401 lines exceed the limit of 400"));
    let full = with("// padding\n".repeat(SHIM_MAX_LINES - SHIM.lines().count()).trim_end());
    if full.lines().count() == SHIM_MAX_LINES {
        compile_shim(&full).unwrap();
    }
}

/// The fixed method table (docs/EXTENSION_HOST_PROTOCOL.md 7): the shim sends
/// and serves exactly these methods, so a new one needs a protocol change.
#[test]
fn shim_names_exactly_the_methods_of_the_protocol() {
    let (javascript, _) = compile_shim(SHIM).unwrap();
    let mut found = BTreeSet::new();
    for quoted in javascript.split('"').skip(1).step_by(2) {
        let method = quoted.contains('.') || quoted.starts_with("$/");
        let name = quoted
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'.' | b'$' | b'/'));
        let prefix = quoted.split(['.', '/']).next().unwrap_or_default();
        if method
            && name
            && matches!(
                prefix,
                "host" | "mcp" | "command" | "panel" | "config" | "state" | "ui" | "$"
            )
        {
            found.insert(quoted.to_owned());
        }
    }
    for single in ["initialize", "shutdown", "log"] {
        assert!(javascript.contains(&format!("\"{single}\"")), "{single}");
    }
    assert_eq!(
        found,
        set(&[
            "$/cancel",
            "command.run",
            "config.update",
            "host.changed",
            "host.run",
            "mcp.changed",
            "mcp.provide",
            "panel.closed",
            "panel.message",
            "panel.open",
            "panel.post",
            "state.update",
            "ui.message",
            "ui.openDialog",
        ])
    );
    // `host.run` knows the five named actions and nothing else.
    for action in [
        "openSettings",
        "focusPanel",
        "installVsix",
        "reloadWindow",
        "showLog",
    ] {
        assert!(javascript.contains(&format!("\"{action}\"")), "{action}");
    }
    assert_eq!(javascript.matches("executeCommand(").count(), 4);
}
