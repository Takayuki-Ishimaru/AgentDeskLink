// Runs inside VS Code's extension host, in VS Code's own runtime (no Node.js is installed for it).
// scripts/native-vsix/tests/vscode_host.rs starts VS Code with this file and judges the outcome
// from the sidecar trace. The completion file records that this entry finished.
const fs = require('node:fs/promises');
const vscode = require('vscode');

const commands = ['agentdesklink.openLogs', 'agentdesklink.emergencyStop', 'agentdesklink.openSettings'];
const settle = ms => new Promise(done => setTimeout(done, ms));

async function waitForPanel() {
  const until = Date.now() + 20000;
  do {
    const trace = await fs.readFile(process.env.ADL_EXTENSION_HOST_TRACE, 'utf8').catch(error => {
      if (error.code === 'ENOENT') return '';
      throw error;
    });
    // panel.open also triggers a render before the Webview script can receive it.
    let ready = false;
    // Ignore the last line until the sidecar finishes writing it.
    for (const line of trace.split('\n').slice(0, -1)) {
      const { dir, method, params } = JSON.parse(line);
      if (dir === 'recv' && method === 'panel.message' && params?.message?.type === 'ready') ready = true;
      if (ready && dir === 'send' && method === 'panel.post') return;
    }
    await settle(100);
  } while (Date.now() < until);
  throw new Error('The AgentDeskLink settings Webview did not complete ready and render');
}

exports.run = async function () {
  const extension = vscode.extensions.getExtension('agentdesklink.agentdesklink');
  if (!extension) throw new Error('the packaged extension is not visible to VS Code');
  await extension.activate();
  const wanted = extension.packageJSON.contributes.commands.map(entry => entry.command);
  const known = await vscode.commands.getCommands(true);
  const missing = wanted.filter(id => !known.includes(id));
  if (missing.length > 0) throw new Error(`commands are not registered: ${missing.join(', ')}`);
  const pause = Number(process.env.ADL_VSCODE_HOST_SETTLE_MS || 2000);
  await settle(pause);
  for (const id of commands) {
    await vscode.commands.executeCommand(id);
    if (id === 'agentdesklink.openSettings' && process.env.ADL_VSCODE_EXPECT_PANEL === '1') await waitForPanel();
    await settle(pause);
  }
  await fs.writeFile(process.env.ADL_VSCODE_ENTRY_DONE, 'ok\n', { flag: 'wx', mode: 0o600 });
};
