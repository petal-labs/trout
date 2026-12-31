import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
} from 'vscode-languageclient/node';

interface ProofStatusEntry {
  symbol: string;
  status: 'proven' | 'refuted' | 'unknown' | string;
  line: number;
  character: number;
  endLine: number;
  endCharacter: number;
  tier?: string;
  certHash?: string;
  detail?: string;
}

interface ProofStatusResponse {
  uri: string;
  entries: ProofStatusEntry[];
}

const DEFAULT_SERVER_COMMAND = 'trout';
const APPROVE_SERVER_COMMAND = 'Run Language Server';

let client: LanguageClient | undefined;
let statusBarItem: vscode.StatusBarItem | undefined;
let provenDecoration: vscode.TextEditorDecorationType | undefined;
let refutedDecoration: vscode.TextEditorDecorationType | undefined;
let unknownDecoration: vscode.TextEditorDecorationType | undefined;
let refreshTimer: NodeJS.Timeout | undefined;
let approvedServerCommand: string | undefined;

export async function activate(context: vscode.ExtensionContext): Promise<void> {
  provenDecoration = vscode.window.createTextEditorDecorationType({
    after: {
      margin: '0 0 0 12px',
      color: new vscode.ThemeColor('testing.iconPassed'),
      fontWeight: '600',
    },
    isWholeLine: false,
  });
  refutedDecoration = vscode.window.createTextEditorDecorationType({
    after: {
      margin: '0 0 0 12px',
      color: new vscode.ThemeColor('testing.iconFailed'),
      fontWeight: '600',
    },
    isWholeLine: false,
  });
  unknownDecoration = vscode.window.createTextEditorDecorationType({
    after: {
      margin: '0 0 0 12px',
      color: new vscode.ThemeColor('editorWarning.foreground'),
      fontWeight: '600',
    },
    isWholeLine: false,
  });

  statusBarItem = vscode.window.createStatusBarItem(
    vscode.StatusBarAlignment.Left,
    100,
  );
  statusBarItem.command = 'trout.refreshProofStatus';
  context.subscriptions.push(
    provenDecoration,
    refutedDecoration,
    unknownDecoration,
    statusBarItem,
  );

  context.subscriptions.push(
    vscode.commands.registerCommand('trout.restartServer', async () => {
      if (await restartLanguageServer(context)) {
        vscode.window.showInformationMessage('Trout language server restarted.');
      }
    }),
    vscode.commands.registerCommand('trout.refreshProofStatus', async () => {
      const editor = vscode.window.activeTextEditor;
      if (editor && editor.document.languageId === 'trout') {
        await updateProofDecorations(editor);
      }
    }),
    vscode.commands.registerCommand('trout.verifyWorkspace', async () => {
      await runVerifyTask();
    }),
    vscode.window.onDidChangeActiveTextEditor((editor) => {
      if (editor && editor.document.languageId === 'trout') {
        scheduleRefresh(editor);
      } else {
        statusBarItem?.hide();
      }
    }),
    vscode.workspace.onDidSaveTextDocument((doc) => {
      const editor = vscode.window.visibleTextEditors.find(
        (e) => e.document.uri.toString() === doc.uri.toString(),
      );
      if (editor && doc.languageId === 'trout') {
        scheduleRefresh(editor);
      }
    }),
    vscode.workspace.onDidChangeTextDocument((event) => {
      if (event.document.languageId !== 'trout') {
        return;
      }
      const editor = vscode.window.visibleTextEditors.find(
        (e) => e.document.uri.toString() === event.document.uri.toString(),
      );
      if (editor) {
        scheduleRefresh(editor);
      }
    }),
    vscode.workspace.onDidChangeConfiguration(async (event) => {
      if (event.affectsConfiguration('trout.server')) {
        await restartLanguageServer(context);
      } else if (event.affectsConfiguration('trout.proofDecorations')) {
        const editor = vscode.window.activeTextEditor;
        if (editor && editor.document.languageId === 'trout') {
          await updateProofDecorations(editor);
        }
      }
    }),
    vscode.workspace.onDidGrantWorkspaceTrust(async () => {
      await startLanguageServer(context);
    }),
  );

  await startLanguageServer(context);
}

function hasWorkspaceServerPathOverride(): boolean {
  const scopes = [
    undefined,
    ...(vscode.workspace.workspaceFolders?.map((folder) => folder.uri) ?? []),
  ];

  return scopes.some((scope) => {
    const inspected = vscode.workspace
      .getConfiguration('trout', scope)
      .inspect<string>('server.path');
    return (
      inspected?.workspaceValue !== undefined ||
      inspected?.workspaceFolderValue !== undefined ||
      inspected?.workspaceLanguageValue !== undefined ||
      inspected?.workspaceFolderLanguageValue !== undefined
    );
  });
}

async function resolveServerCommand(): Promise<string | undefined> {
  if (!vscode.workspace.isTrusted) {
    return undefined;
  }

  if (hasWorkspaceServerPathOverride()) {
    await vscode.window.showErrorMessage(
      'Trout refused trout.server.path because executable paths must be configured in User Settings, not workspace settings.',
    );
    return undefined;
  }

  const command = vscode.workspace
    .getConfiguration('trout')
    .get<string>('server.path', DEFAULT_SERVER_COMMAND);
  if (command === DEFAULT_SERVER_COMMAND || command === approvedServerCommand) {
    return command;
  }

  const choice = await vscode.window.showWarningMessage(
    `Trout is configured to execute the non-default language server "${command}". Continue only if you trust this executable.`,
    { modal: true },
    APPROVE_SERVER_COMMAND,
  );
  if (choice !== APPROVE_SERVER_COMMAND) {
    return undefined;
  }

  approvedServerCommand = command;
  return command;
}

async function startLanguageServer(
  context: vscode.ExtensionContext,
): Promise<boolean> {
  if (client) {
    return true;
  }

  const command = await resolveServerCommand();
  if (!command) {
    return false;
  }

  const cfg = vscode.workspace.getConfiguration('trout');
  const extraArgs = cfg.get<string[]>('server.extraArgs', []);

  const serverOptions: ServerOptions = {
    command,
    args: ['lsp', ...extraArgs],
    options: {
      cwd: context.extensionPath,
    },
  };

  const clientOptions: LanguageClientOptions = {
    documentSelector: [
      { scheme: 'file', language: 'trout' },
      { scheme: 'untitled', language: 'trout' },
    ],
    synchronize: {
      fileEvents: [
        vscode.workspace.createFileSystemWatcher('**/trout.toml'),
        vscode.workspace.createFileSystemWatcher('**/*.tr'),
      ],
    },
    outputChannelName: 'Trout Language Server',
  };

  client = new LanguageClient(
    'trout-lsp',
    'Trout Language Server',
    serverOptions,
    clientOptions,
  );

  context.subscriptions.push(client);
  await client.start();

  const active = vscode.window.activeTextEditor;
  if (active && active.document.languageId === 'trout') {
    await updateProofDecorations(active);
  }
  return true;
}

async function restartLanguageServer(
  context: vscode.ExtensionContext,
): Promise<boolean> {
  if (client) {
    try {
      await client.stop();
    } catch {
      // Ignore shutdown errors during restart.
    }
    client = undefined;
  }
  return startLanguageServer(context);
}

function scheduleRefresh(editor: vscode.TextEditor): void {
  if (refreshTimer) {
    clearTimeout(refreshTimer);
  }
  refreshTimer = setTimeout(() => {
    void updateProofDecorations(editor);
  }, 150);
}

async function updateProofDecorations(
  editor: vscode.TextEditor,
): Promise<void> {
  if (
    !client ||
    !provenDecoration ||
    !refutedDecoration ||
    !unknownDecoration
  ) {
    return;
  }
  const enabled = vscode.workspace
    .getConfiguration('trout')
    .get<boolean>('proofDecorations.enabled', true);
  if (!enabled) {
    editor.setDecorations(provenDecoration, []);
    editor.setDecorations(refutedDecoration, []);
    editor.setDecorations(unknownDecoration, []);
    statusBarItem?.hide();
    return;
  }

  let response: ProofStatusResponse | undefined;
  try {
    response = await client.sendRequest<ProofStatusResponse>(
      'trout/proofStatus',
      {
        textDocument: { uri: editor.document.uri.toString() },
      },
    );
  } catch {
    return;
  }

  const provenOpts: vscode.DecorationOptions[] = [];
  const refutedOpts: vscode.DecorationOptions[] = [];
  const unknownOpts: vscode.DecorationOptions[] = [];

  for (const entry of response?.entries ?? []) {
    const lineIdx = Math.min(
      Math.max(0, entry.line),
      Math.max(0, editor.document.lineCount - 1),
    );
    const lineText = editor.document.lineAt(lineIdx);
    const pos = lineText.range.end;
    const range = new vscode.Range(pos, pos);
    const hover = new vscode.MarkdownString(
      `**${entry.symbol}** — \`${entry.status}\`${entry.detail ? `\n\n${entry.detail}` : ''}`,
    );

    if (entry.status === 'proven') {
      provenOpts.push({
        range,
        hoverMessage: hover,
        renderOptions: {
          after: { contentText: '✓ proven' },
        },
      });
    } else if (entry.status === 'refuted') {
      refutedOpts.push({
        range,
        hoverMessage: hover,
        renderOptions: {
          after: { contentText: '✗ refuted' },
        },
      });
    } else {
      unknownOpts.push({
        range,
        hoverMessage: hover,
        renderOptions: {
          after: { contentText: '? unknown' },
        },
      });
    }
  }

  editor.setDecorations(provenDecoration, provenOpts);
  editor.setDecorations(refutedDecoration, refutedOpts);
  editor.setDecorations(unknownDecoration, unknownOpts);

  if (statusBarItem) {
    const total = provenOpts.length + refutedOpts.length + unknownOpts.length;
    if (total === 0) {
      statusBarItem.text = '$(shield) Trout';
    } else {
      const parts: string[] = [];
      if (provenOpts.length > 0) parts.push(`✓ ${provenOpts.length}`);
      if (refutedOpts.length > 0) parts.push(`✗ ${refutedOpts.length}`);
      if (unknownOpts.length > 0) parts.push(`? ${unknownOpts.length}`);
      statusBarItem.text = `$(shield) Trout: ${parts.join('  ')}`;
    }
    statusBarItem.tooltip = 'Click to refresh Trout formal verification badges';
    statusBarItem.show();
  }
}

function findNearestManifest(startFile: string): string | undefined {
  let dir = path.dirname(startFile);
  for (;;) {
    const candidate = path.join(dir, 'trout.toml');
    if (fs.existsSync(candidate)) {
      return candidate;
    }
    const parent = path.dirname(dir);
    if (parent === dir) {
      return undefined;
    }
    dir = parent;
  }
}

async function runVerifyTask(): Promise<void> {
  const troutBin = await resolveServerCommand();
  if (!troutBin) {
    return;
  }
  const active = vscode.window.activeTextEditor;
  let targetArgs: string[] = [];
  if (active && active.document.uri.scheme === 'file') {
    const manifest = findNearestManifest(active.document.uri.fsPath);
    targetArgs = manifest
      ? ['--manifest', manifest]
      : [active.document.uri.fsPath];
  } else if (vscode.workspace.workspaceFolders?.[0]) {
    const rootManifest = path.join(
      vscode.workspace.workspaceFolders[0].uri.fsPath,
      'trout.toml',
    );
    if (fs.existsSync(rootManifest)) {
      targetArgs = ['--manifest', rootManifest];
    }
  }
  const task = new vscode.Task(
    { type: 'trout', command: 'verify' },
    vscode.TaskScope.Workspace,
    'Verify Active File or Workspace',
    'Trout',
    new vscode.ProcessExecution(troutBin, ['verify', ...targetArgs]),
  );
  task.presentationOptions = {
    reveal: vscode.TaskRevealKind.Always,
    panel: vscode.TaskPanelKind.Dedicated,
  };
  await vscode.tasks.executeTask(task);
}

export async function deactivate(): Promise<void> {
  if (refreshTimer) {
    clearTimeout(refreshTimer);
  }
  if (client) {
    await client.stop();
  }
}
