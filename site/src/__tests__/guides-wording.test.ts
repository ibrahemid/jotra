import { describe, it, expect } from 'vitest';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import release from '../data/release.json';
import { getReleaseNames } from '../lib/release-names';

const ROOT = join(process.cwd(), '..');
const read = (...parts: string[]): string => readFileSync(join(ROOT, ...parts), 'utf8');
/** A file's text with every run of white space as one space, so a line break hides nothing. */
const prose = (...parts: string[]): string => read(...parts).replace(/\s+/g, ' ');

/** The label of a button in Settings, General, found by its action. */
function settingsButton(action: string): string {
  const label = prose('src', 'components', 'SettingsModal', 'sections', 'General.tsx').match(
    new RegExp(`data-action="${action}".*?> ([^<>{}]+) </Button>`),
  )?.[1];
  if (label === undefined) throw new Error(`General.tsx has no ${action} button with a written label`);
  return label;
}

/** The value of a string constant in jotra-core. */
function coreConstant(file: string, name: string): string {
  const value = read('crates', 'jotra-core', 'src', file).match(new RegExp(`^pub const ${name}: &str = "([^"]+)";$`, 'm'))?.[1];
  if (value === undefined) throw new Error(`${file} no longer holds ${name} as a string`);
  return value;
}

describe('the steps for a folder Obsidian uses', () => {
  const steps = {
    'the setup guide': prose('site', 'src', 'pages', 'guides', 'obsidian-vault-files.astro'),
    'the one folder guide': prose('site', 'src', 'pages', 'guides', 'obsidian.astro'),
    'docs/importing-from-obsidian.md': prose('docs', 'importing-from-obsidian.md'),
  };

  it.each(Object.entries(steps))('name the button that moves no file in %s', (_, text) => {
    expect(text).toContain(
      `Settings, General, Folder, ${settingsButton('notes-use-another')}: choose the folder Obsidian uses. No file moves; the files in Jotra's own folder stay there.`,
    );
    expect(text).not.toContain(settingsButton('notes-move'));
  });

  it('are told apart from moving Jotra\'s folder on the files page', () => {
    expect(prose('site', 'src', 'pages', 'docs', 'files.astro')).toContain(
      `until you move it with ${settingsButton('notes-move')}, or switch to a folder you already have with ${settingsButton('notes-use-another')}, in Settings, General, Folder.`,
    );
  });
});

describe('the Uninstall steps', () => {
  const names = new Map(Object.entries(getReleaseNames(release)));
  const steps = (prose('site', 'src', 'pages', 'download.astro').split('<h2>Uninstall</h2>')[1] ?? '')
    .replaceAll('<wbr />', '')
    .replace(/\{names\.(\w+)\}/g, (written, name: string) => String(names.get(name) ?? written));

  it('name the files the app writes outside its data folder', () => {
    const product: string = JSON.parse(read('src-tauri', 'tauri.conf.json')).productName;
    const applications = read('crates', 'jotra-core', 'src', 'linux_rename.rs').match(/home\.join\("([^"]+\/applications)"\)/)?.[1];
    expect(applications).toBeDefined();
    for (const path of [
      coreConstant('cli_install.rs', 'SYSTEM_LINK'),
      `~/${coreConstant('bundle_rename.rs', 'LAUNCH_AGENTS_FOLDER')}/${product}.plist`,
      `~/${applications}/${coreConstant('default_app.rs', 'APPIMAGE_LINK_ENTRY')}`,
      `~/${coreConstant('linux_rename.rs', 'AUTOSTART_FOLDER')}/${product}.desktop`,
    ]) {
      expect(steps, path).toContain(`<code>${path}</code>`);
    }
  });

  it('name the app link and the command that installs under the old name leave on macOS', () => {
    const link = read('scripts', 'build-mac-pkg.sh').match(/^LEGACY_APP="\$APPLICATIONS\/(.+)"$/m)?.[1];
    expect(link).toBeDefined();
    expect(steps).toContain(`<code>/Applications/${link}</code>`);
    const folder = coreConstant('cli_install.rs', 'SYSTEM_LINK').replace(/\/[^/]+$/, '');
    expect(steps).toContain(`<code>${folder}/${coreConstant('legacy_names.rs', 'COMMAND_NAME')}</code>`);
  });

  it('turn Open at login off before the Windows uninstall, which leaves its registry value', () => {
    const installer = ['cli-path.wxs', 'legacy-progids.wxs'].map((file) => read('src-tauri', 'wix', file)).join('\n');
    expect(installer).not.toContain('CurrentVersion\\Run');
    expect(steps).toMatch(/On Windows, turn off Open at login .+ then uninstall/);
  });

  it('name the command in the home folder for an AppImage whose Settings installed it', () => {
    const folder = `~/${coreConstant('cli_install.rs', 'USER_BIN')}`;
    const command = coreConstant('cli_install.rs', 'COMMAND_NAME');
    const legacyCommand = coreConstant('legacy_names.rs', 'COMMAND_NAME');
    expect(steps).toContain(
      `Delete <code>${folder}/${command}</code> and <code>${folder}/${legacyCommand}</code> if you used install.sh or installed the command from Settings.`,
    );
  });
});
