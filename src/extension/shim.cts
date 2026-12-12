// The only JavaScript the VS Code extension host loads. It relays VS Code API calls for the sidecar
// (`agentdesklink --host-extension`) and holds no product logic: docs/EXTENSION_HOST_PROTOCOL.md.
// scripts/native-vsix/tests/shim_limits.rs enforces its size, imports and API use.
import vscode = require('vscode');
import cp = require('node:child_process');
import path = require('node:path');

type Json = Record<string, any>;
interface Conn {
  proc: cp.ChildProcessWithoutNullStreams;
  buffer: Buffer;
  nextId: number;
  lastIn: number;
  pending: Map<number, (error?: Json, value?: any) => unknown>;
  inbound: Set<number>;
  gone: Promise<void>;
}

const PROTOCOL = 1;
const MAX_LINE = 1024 * 1024;
const MAX_UNSENT = 4 * 1024 * 1024;
const MAX_PENDING = 64;
const MAX_PANEL_MESSAGE = 256 * 1024;
const RESTART_DELAYS = [500, 2000, 8000];
const NO_RUNTIME =
  'AgentDeskLink: この環境向けのネイティブランタイムが同梱されていないため利用できません / AgentDeskLink is unavailable because this package has no native runtime for this platform.';
const MISMATCH =
  'AgentDeskLink: 拡張機能とネイティブランタイムの版が一致しません。拡張機能を再インストールしてください / The extension and its native runtime do not match. Reinstall the extension.';
const RESTARTING = 'AgentDeskLink: ネイティブランタイムを再起動しています / The native runtime is restarting.';
const STOPPED =
  'AgentDeskLink: ネイティブランタイムを起動できません。コマンドを実行すると再試行します / The native runtime could not be started. Run a command to try again.';
const NO_PANEL = 'AgentDeskLink: 設定パネルを表示できません / The settings panel could not be shown.';

let ctx: vscode.ExtensionContext;
let channel: vscode.OutputChannel;
let keys: string[] = [];
let seq = 1;
let live: Conn | undefined; // answered `initialize`
let current: Conn | undefined; // spawned, maybe not yet initialized
let starting: Promise<Conn | undefined> | undefined;
let view: vscode.WebviewView | undefined;
let restarts = 0;
let notice = RESTARTING;
let halted = false; // protocol mismatch: never restart
let stopping = false;
const mcpChanged = new vscode.EventEmitter<void>();
const failure = (code: string, message: string): Json => ({ code, message });
const rejected = (): Json => failure('rejected', '許可されていない要求です / The request is not permitted');
const delay = (ms: number): Promise<void> => new Promise(done => setTimeout(done, ms));

function snapshot(): Json {
  const settings = vscode.workspace.getConfiguration('agentdesklink');
  const config: Json = {};
  for (const key of keys) {
    const scoped = settings.inspect(key);
    config[key] = {
      value: settings.get(key),
      global: scoped?.globalValue,
      workspace: scoped?.workspaceValue,
      folder: scoped?.workspaceFolderValue,
    };
  }
  const folders = (vscode.workspace.workspaceFolders ?? []).map(f => ({ uri: f.uri.toString(), fsPath: f.uri.fsPath }));
  return { seq, trusted: vscode.workspace.isTrusted, folders, config };
}

function send(c: Conn, message: Json): boolean {
  const line = JSON.stringify(message);
  if (c !== current || Buffer.byteLength(line) > MAX_LINE) return false;
  c.proc.stdin.write(line + '\n');
  if (c.proc.stdin.writableLength > MAX_UNSENT || c.pending.size > MAX_PENDING) c.proc.kill();
  return true;
}

function request(c: Conn, method: string, params: Json, ms: number, token?: vscode.CancellationToken): Promise<any> {
  return new Promise((resolve, reject) => {
    const id = c.nextId++;
    const settle = (cancel: boolean): boolean => {
      if (!c.pending.delete(id)) return false;
      clearTimeout(timer);
      watch?.dispose();
      if (cancel) send(c, { method: '$/cancel', params: { id } });
      return true;
    };
    const timer = setTimeout(() => settle(true) && reject(failure('timeout', method)), ms);
    const watch = token?.onCancellationRequested(() => settle(true) && reject(failure('cancelled', method)));
    c.pending.set(id, (error, value) => settle(false) && (error ? reject(error) : resolve(value)));
    if (!send(c, { id, method, params })) c.pending.get(id)?.(failure('closed', method));
  });
}

// The five named actions of `host.run`. No other command can be executed.
const ACTIONS = new Map<string, (p: Json) => unknown>([
  ['openSettings', () => vscode.commands.executeCommand('workbench.action.openSettings', 'agentdesklink')],
  ['focusPanel', () => vscode.commands.executeCommand('agentdesklink.settings.focus')],
  [
    'installVsix',
    p => vscode.commands.executeCommand('workbench.extensions.installExtension', vscode.Uri.file(p.path)),
  ],
  ['reloadWindow', () => vscode.commands.executeCommand('workbench.action.reloadWindow')],
  ['showLog', () => channel.show(true)],
]);

// The fixed table of requests the sidecar may make (protocol 7.2). Nothing else runs.
async function effect(method: string, p: Json): Promise<unknown> {
  switch (method) {
    case 'config.update': {
      if (!keys.includes(p.key) || (p.target !== 'global' && p.target !== 'workspace')) throw rejected();
      const target = p.target === 'global' ? vscode.ConfigurationTarget.Global : vscode.ConfigurationTarget.Workspace;
      await vscode.workspace.getConfiguration('agentdesklink').update(p.key, p.value ?? undefined, target);
      return null;
    }
    case 'state.update': {
      if (typeof p.key !== 'string' || !p.key.startsWith('agentdesklink.')) throw rejected();
      if (p.scope !== 'global' && p.scope !== 'workspace') throw rejected();
      await (p.scope === 'global' ? ctx.globalState : ctx.workspaceState).update(p.key, p.value ?? undefined);
      return null;
    }
    case 'ui.message': {
      if (typeof p.text !== 'string' || !Array.isArray(p.items)) throw failure('invalid_params', method);
      const items = p.items.map((i: Json) => ({ title: i.title, isCloseAffordance: i.close === true, id: i.id }));
      const options = { modal: p.modal === true, detail: typeof p.detail === 'string' ? p.detail : undefined };
      const picked =
        p.level === 'error'
          ? await vscode.window.showErrorMessage(p.text, options, ...items)
          : p.level === 'warning'
            ? await vscode.window.showWarningMessage(p.text, options, ...items)
            : await vscode.window.showInformationMessage(p.text, options, ...items);
      return picked?.id ?? null;
    }
    case 'ui.openDialog': {
      const picked = await vscode.window.showOpenDialog({
        title: typeof p.title === 'string' ? p.title : undefined,
        openLabel: typeof p.openLabel === 'string' ? p.openLabel : undefined,
        defaultUri: typeof p.defaultPath === 'string' ? vscode.Uri.file(p.defaultPath) : undefined,
        canSelectFiles: p.canSelectFiles === true,
        canSelectFolders: p.canSelectFolders === true,
        canSelectMany: false,
        filters: p.filters ?? undefined,
      });
      return picked?.[0]?.fsPath ?? null;
    }
    case 'host.run': {
      const action = ACTIONS.get(p.action);
      if (!action) throw rejected();
      if (p.action === 'installVsix' && typeof p.path !== 'string') throw failure('invalid_params', method);
      await action(p);
      return null;
    }
    default:
      throw failure('unknown_method', method);
  }
}

function serve(c: Conn, id: number, method: string, params: Json): void {
  if (!Number.isSafeInteger(id) || id <= c.lastIn) return void c.proc.kill();
  c.lastIn = id;
  c.inbound.add(id);
  // A request answered by `$/cancel` has left `inbound`, so a late pick is dropped.
  const reply = (body: Json): unknown => c.inbound.delete(id) && send(c, { id, ...body });
  effect(method, params).then(
    result => reply({ result: result ?? null }),
    error => {
      if (!(error instanceof Error) && typeof error?.code === 'string') return reply({ error }); // made by `failure`
      channel.appendLine(`${method}: ${error}`);
      return reply({ error: failure('failed', '操作に失敗しました / The operation failed') });
    },
  );
}

function notified(c: Conn, method: string, p: Json): void {
  if (method === '$/cancel') {
    if (c.inbound.delete(p.id)) send(c, { id: p.id, error: failure('cancelled', '取り消されました / Cancelled') });
  } else if (method === 'log') {
    if (p.dropped) channel.appendLine(`(${p.dropped} 行を省略しました / lines were dropped)`);
    channel.appendLine(String(p.text));
  } else if (method === 'mcp.changed') mcpChanged.fire();
  else if (method === 'panel.post') void view?.webview.postMessage(p.message);
}

function received(c: Conn, chunk: Buffer): void {
  c.buffer = Buffer.concat([c.buffer, chunk]);
  for (;;) {
    const end = c.buffer.indexOf(10);
    if (end < 0 ? c.buffer.length > MAX_LINE : end > MAX_LINE) return void c.proc.kill();
    if (end < 0) return;
    let m: Json;
    try {
      m = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(c.buffer.subarray(0, end)));
      if (typeof m !== 'object' || m === null || Array.isArray(m)) throw new Error('not an object');
    } catch {
      return void c.proc.kill();
    }
    c.buffer = c.buffer.subarray(end + 1);
    const params: Json = typeof m.params === 'object' && m.params !== null ? m.params : {};
    if (typeof m.method === 'string') {
      if (m.id === undefined) notified(c, m.method, params);
      else serve(c, m.id, m.method, params);
    } else if (Number.isSafeInteger(m.id) && m.id >= 1 && m.id < c.nextId && ('result' in m || 'error' in m)) {
      const waiter = c.pending.get(m.id); // already settled (cancelled, timed out): dropped
      if ('error' in m) waiter?.(typeof m.error?.code === 'string' ? m.error : failure('failed', ''));
      else waiter?.(undefined, m.result);
    } else return void c.proc.kill();
  }
}

const page = (text: string): string =>
  `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'"></head><body><p>${text}</p></body></html>`;

async function paint(): Promise<void> {
  const v = view;
  const c = live;
  if (!v) return;
  if (!c) return void (v.webview.html = page(notice));
  const media = (name: string): string =>
    String(v.webview.asWebviewUri(vscode.Uri.joinPath(ctx.extensionUri, 'media', name)));
  const resources = { css: media('settings.css'), js: media('settings.js'), brand: media('brand-mark.png') };
  try {
    const opened = await request(c, 'panel.open', { cspSource: v.webview.cspSource, resources }, 10000);
    if (view === v && live === c) v.webview.html = String(opened.html);
  } catch {
    if (view === v && live === c) v.webview.html = page(NO_PANEL);
  }
}

function closed(c: Conn): void {
  if (current !== c) return;
  current = live = undefined;
  for (const waiter of [...c.pending.values()]) waiter(failure('closed', ''));
  if (stopping) return;
  mcpChanged.fire(); // the provider now answers with no definition
  const wait = halted ? undefined : RESTART_DELAYS[restarts++];
  notice = halted ? notice : wait === undefined ? STOPPED : RESTARTING;
  starting = wait === undefined ? undefined : delay(wait).then(() => (stopping ? undefined : launch(true)));
  void paint();
}

async function initialize(c: Conn, restart: boolean): Promise<Conn | undefined> {
  const state = (stored: vscode.Memento): Json => Object.fromEntries(stored.keys().map(key => [key, stored.get(key)]));
  const params = {
    protocol: PROTOCOL,
    extensionVersion: String(ctx.extension.packageJSON.version),
    extensionPath: ctx.extensionPath,
    globalStoragePath: ctx.globalStorageUri.fsPath,
    execPath: process.execPath,
    platform: process.platform,
    arch: process.arch,
    language: vscode.env.language,
    machineId: vscode.env.machineId,
    remoteName: vscode.env.remoteName ?? null,
    extensions: vscode.extensions.all.map(extension => extension.id),
    globalState: state(ctx.globalState),
    workspaceState: state(ctx.workspaceState),
    snapshot: snapshot(),
    restart,
  };
  try {
    await request(c, 'initialize', params, 10000);
  } catch (error) {
    if ((error as Json).code === 'protocol_mismatch') {
      halted = true;
      void vscode.window.showErrorMessage((notice = MISMATCH));
    }
    c.proc.kill();
    return undefined;
  }
  live = c;
  // A change that arrived while the sidecar was starting was not sent: bring it up to date.
  if (params.snapshot.seq !== seq) changed('config', keys, 0);
  mcpChanged.fire();
  void paint();
  return c;
}

function attach(proc: cp.ChildProcessWithoutNullStreams): Conn {
  // `close` follows the last output; the timer covers a pipe some other process still holds.
  const gone = new Promise<void>(done => {
    proc.once('close', () => done());
    proc.once('exit', () => setTimeout(done, 500));
  });
  const c: Conn = { proc, gone, buffer: Buffer.alloc(0), nextId: 1, lastIn: 0, pending: new Map(), inbound: new Set() };
  current = c;
  proc.stdout.on('data', (chunk: Buffer) => received(c, chunk));
  proc.stderr.on('data', (chunk: Buffer) => channel.append(String(chunk)));
  void gone.then(() => closed(c));
  return c;
}

// Tries `runtime/<platform>-<arch>/` and then `runtime/`; the sidecar verifies itself.
function launch(restart: boolean): Promise<Conn | undefined> {
  const name = process.platform === 'win32' ? 'agentdesklink.exe' : 'agentdesklink';
  const runtime = path.join(ctx.extensionPath, 'runtime');
  const files = [path.join(runtime, `${process.platform}-${process.arch}`, name), path.join(runtime, name)];
  let absent = true;
  return new Promise(resolve => {
    const attempt = (index: number, repaired: boolean): void => {
      const file = files[index];
      if (file === undefined) {
        notice = absent ? NO_RUNTIME : STOPPED;
        starting = undefined; // the next command tries again
        void paint();
        return resolve(undefined);
      }
      const proc = cp.spawn(file, ['--host-extension'], { cwd: ctx.extensionPath, windowsHide: true });
      proc.stdin.on('error', () => undefined); // a dead sidecar is handled by its exit
      proc.once('error', (error: NodeJS.ErrnoException) => {
        if (error.code === 'EACCES' && !repaired && process.platform !== 'win32')
          return void cp.execFile('/bin/chmod', ['755', file], () => attempt(index, true));
        absent &&= error.code === 'ENOENT';
        attempt(index + 1, false);
      });
      proc.once('spawn', () => resolve(initialize(attach(proc), restart)));
    };
    attempt(0, false);
  });
}

function changed(cause: string, changedKeys: string[], step = 1): void {
  seq += step;
  if (live) send(live, { method: 'host.changed', params: { seq, cause, keys: changedKeys, snapshot: snapshot() } });
}

async function runCommand(id: string): Promise<void> {
  const c = live ?? (await (starting ??= halted ? undefined : launch(true)));
  if (!c) return void vscode.window.showWarningMessage(notice);
  await request(c, 'command.run', { id }, 10000).catch(e => {
    channel.appendLine(`${id}: ${e.code} ${e.message}`);
    if (id === 'agentdesklink.openSettings') throw new Error(NO_PANEL);
  });
}

async function provide(token: vscode.CancellationToken): Promise<vscode.McpServerDefinition[]> {
  const c = live;
  if (!c) return [];
  const answer: Json = await request(c, 'mcp.provide', { seq }, 30000, token).catch(() => ({}));
  // Definitions computed for an older host state are never published.
  if (answer.seq !== seq || live !== c || !Array.isArray(answer.definitions)) return [];
  const folders = vscode.workspace.workspaceFolders ?? [];
  return answer.definitions.map((d: Json) => {
    const definition = new vscode.McpStdioServerDefinition(d.label, d.command, d.args, d.env, d.version);
    const at = d.cwdFolder;
    definition.cwd = (typeof at === 'number' ? folders[at] : folders.find(f => f.uri.toString() === at))?.uri;
    return definition;
  });
}

function resolveWebviewView(v: vscode.WebviewView): Promise<void> {
  view = v;
  v.webview.options = { enableScripts: true, localResourceRoots: [vscode.Uri.joinPath(ctx.extensionUri, 'media')] };
  v.webview.onDidReceiveMessage(message => {
    const fits = Buffer.byteLength(JSON.stringify(message ?? null)) <= MAX_PANEL_MESSAGE;
    if (live && fits) send(live, { method: 'panel.message', params: { message } });
  });
  v.onDidDispose(() => {
    if (view !== v) return;
    view = undefined;
    if (live) send(live, { method: 'panel.closed', params: {} });
  });
  return paint();
}

function activate(context: vscode.ExtensionContext): void {
  ctx = context;
  const manifest = context.extension.packageJSON;
  channel = vscode.window.createOutputChannel('AgentDeskLink');
  keys = Object.keys(manifest.contributes.configuration.properties).map(key => key.replace(/^agentdesklink\./, ''));
  const commands: string[] = manifest.contributes.commands.map((entry: Json) => entry.command);
  context.subscriptions.push(
    channel,
    mcpChanged,
    ...commands.map(id => vscode.commands.registerCommand(id, () => runCommand(id))),
    vscode.lm.registerMcpServerDefinitionProvider('agentdesklink.mcp', {
      onDidChangeMcpServerDefinitions: mcpChanged.event,
      provideMcpServerDefinitions: provide,
    }),
    vscode.window.registerWebviewViewProvider('agentdesklink.settings', { resolveWebviewView }),
    vscode.workspace.onDidChangeConfiguration(event => {
      const touched = keys.filter(key => event.affectsConfiguration(`agentdesklink.${key}`));
      if (event.affectsConfiguration('agentdesklink')) changed('config', touched);
    }),
    vscode.workspace.onDidChangeWorkspaceFolders(() => changed('folders', [])),
    vscode.workspace.onDidGrantWorkspaceTrust(() => changed('trust', [])),
  );
  starting = launch(false);
}

async function deactivate(): Promise<void> {
  stopping = true;
  const c = current;
  if (!c) return;
  const exited = (ms: number): Promise<boolean> => Promise.race([c.gone.then(() => true), delay(ms).then(() => false)]);
  request(c, 'shutdown', {}, 3000).catch(() => undefined);
  if (await exited(1500)) return;
  c.proc.stdin.end();
  if (!(await exited(1500))) c.proc.kill();
}

export = { activate, deactivate };
