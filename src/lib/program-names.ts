export const PROGRAM_NAMES: ReadonlyMap<string, string> = new Map([
  ["claude-code", "Claude Code"],
  ["claude-desktop", "Claude Desktop"],
  ["claude-ai", "Claude Desktop"],
  ["codex", "Codex"],
  ["codex-cli", "Codex"],
  ["codex-mcp-client", "Codex"],
  ["cursor", "Cursor"],
  ["cursor-vscode", "Cursor"],
  ["vscode", "VS Code"],
  ["code", "VS Code"],
  ["Visual Studio Code", "VS Code"],
  ["gemini-cli", "Gemini CLI"],
  ["gemini-cli-mcp-client", "Gemini CLI"],
  ["lm-studio", "LM Studio"],
  ["lmstudio", "LM Studio"],
]);

export const AGENT_MODE_PREFIX = "local-agent-mode-";
export const AGENT_MODE_NAME = "Claude Desktop, agent mode";

export function displayProgramName(sent: string): string {
  if (sent.startsWith(AGENT_MODE_PREFIX)) return AGENT_MODE_NAME;
  return PROGRAM_NAMES.get(sent) ?? sent;
}
