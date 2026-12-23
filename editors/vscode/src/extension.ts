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

let client: LanguageClient | undefined;
let statusBarItem: vscode.StatusBarItem | undefined;
let provenDecoration: vscode.TextEditorDecorationType | undefined;
let refutedDecoration: vscode.TextEditorDecorationType | undefined;
let unknownDecoration: vscode.TextEditorDecorationType | undefined;
let refreshTimer: NodeJS.Timeout | undefined;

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
      await restartLanguageServer(context);
      vscode.window.showInformationMessage('Trout language server restarted.');
    }),
    vscode.commands.registerCommand('trout.refreshProofStatus', async () => {
      const editor = vscode.window.activeTextEditor;
      if (editor && editor.document.languageId === 'trout') {
        await updateProofDecorations(editor);
      }
    }),
    vscode.commands.registerCommand('trout.verifyWorkspace', () => {
      runVerifyInTerminal();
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
  );

  await startLanguageServer(context);
}

async function startLanguageServer(
  context: vscode.ExtensionContext,
): Promise<void> {
  const cfg = vscode.workspace.getConfiguration('trout');
  const command = cfg.get<string>('server.path', 'trout');
  const extraArgs = cfg.get<string[]>('server.extraArgs', []);

  const serverOptions: ServerOptions = {
    command,
    args: ['lsp', ...extraArgs],
    options: {
      cwd: vscode.workspace.workspaceFolders?.[0]?.uri.fsPath,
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
}

async function restartLanguageServer(
  context: vscode.ExtensionContext,
): Promise<void> {
  if (client) {
    try {
      await client.stop();
    } catch {
      // Ignore shutdown errors during restart.
    }
    client = undefined;
  }
  await startLanguageServer(context);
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

function runVerifyInTerminal(): void {
  const cfg = vscode.workspace.getConfiguration('trout');
  const troutBin = cfg.get<string>('server.path', 'trout');
  const active = vscode.window.activeTextEditor;
  let targetArg = '';
  if (active && active.document.uri.scheme === 'file') {
    const manifest = findNearestManifest(active.document.uri.fsPath);
    targetArg = manifest
      ? `--manifest "${manifest}"`
      : `"${active.document.uri.fsPath}"`;
  } else if (vscode.workspace.workspaceFolders?.[0]) {
    const rootManifest = path.join(
      vscode.workspace.workspaceFolders[0].uri.fsPath,
      'trout.toml',
    );
    if (fs.existsSync(rootManifest)) {
      targetArg = `--manifest "${rootManifest}"`;
    }
  }
  const term = vscode.window.createTerminal('Trout Verify');
  term.show();
  term.sendText(`${troutBin} verify ${targetArg}`.trim());
}

export async function deactivate(): Promise<void> {
  if (refreshTimer) {
    clearTimeout(refreshTimer);
  }
  if (client) {
    await client.stop();
  }
}
