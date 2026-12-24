import { always, eventually, now } from "@antithesishq/bombadil";
import {
  body,
  cursorOn,
  cursorVisible,
  escape,
  exactRow,
  explore,
  fileStatus,
  line,
  resize,
  rows,
  text,
} from "./common.ts";
import type { State } from "@antithesishq/bombadil/terminal";

const help = (state: State, title: string) => exactRow(state, `Help: ${title}`);
const files = (state: State) =>
  rows(state).some((row) => /^ NOR  Files(?:\s|$)/.test(row)) &&
  rows(state).some((row) => /^\s*diff\.txt(?:\s|$)/.test(row.split("│")[0]));
const changes = (state: State) =>
  line(state, 0).split("│")[0].trimEnd() === "[Changes]  History";
const history = (state: State) =>
  line(state, 0).split("│")[0].trimEnd() === "Changes  [History]";
const commitFiles = (state: State) =>
  /^Changes  \[History\]  Commit › [a-f0-9]{8}$/.test(
    line(state, 0).split("│")[0].trimEnd(),
  ) &&
  /^A\s+diff\.txt\s+\+40\s+-0$/.test(
    line(state, 1).split("│")[0].trimEnd(),
  );
const fixtureLine = (marker: string, number: number) =>
  `${number} ${marker}_${String(number - 1).padStart(2, "0")}`;
const previewDividers = (state: State) =>
  [...state.grid.rowText(0)].flatMap((cell, column) => cell === "│" ? [column] : []);
function previewRows(state: State): string[][] {
  const dividers = [-1, ...previewDividers(state)];
  return Array.from({ length: state.grid.size.rows }, (_, row) => {
    const rendered = state.grid.rowText(row);
    return dividers.map((start, index) =>
      rendered.slice(start + 1, dividers[index + 1]),
    );
  });
}
const previewGutter = /^▏? *[▊┃]? *(\d+)(?: |$)/;
function previewPaneShows(pane: string | undefined, expected: string): boolean {
  const [number, source] = expected.split(" ");
  if (pane === undefined) return false;
  const gutter = pane.match(previewGutter);
  if (!gutter || gutter[1] !== number) return false;
  const cells = pane.slice(gutter[0].length).replace(/▕ *$/, "");
  const visible = cells.trimEnd();
  if (source === undefined) return visible === "";
  return (
    visible.length >= source.lastIndexOf("_") &&
    source.includes(visible) &&
    (visible.length === cells.length || source.endsWith(visible))
  );
}
const unstagedLineVisible = (state: State, number: number) =>
  previewRows(state).some(
    (panes) =>
      previewPaneShows(panes.at(-2), fixtureLine("BASELINE_ALPHA", number)) &&
      previewPaneShows(panes.at(-1), fixtureLine("WORKTREE_BETA", number)),
  );
const currentPreviewLineVisible = (state: State, expected: string) =>
  previewRows(state).some((panes) =>
    previewPaneShows(panes.at(-1), expected),
  );
const indexPreviewLineVisible = (state: State, expected: string) =>
  previewRows(state).some((panes) =>
    previewPaneShows(panes.at(-2), expected),
  );
function currentPreviewCursorPane(state: State): string | undefined {
  if (!cursorVisible(state)) return undefined;
  const { row, column } = state.cursor.position;
  const divider = previewDividers(state).at(-1);
  if (divider !== undefined && column > divider) {
    return state.grid.rowText(row).slice(divider + 1);
  }
}
const currentPreviewCursorOn = (state: State, expected: string) =>
  previewPaneShows(currentPreviewCursorPane(state), expected);
const changesListFocused = (state: State) =>
  changes(state) && !cursorVisible(state);
const worktreeEndVisible = (state: State) =>
  currentPreviewCursorOn(state, "41") &&
  currentPreviewLineVisible(state, fixtureLine("WORKTREE_BETA", 40)) &&
  indexPreviewLineVisible(state, fixtureLine("BASELINE_ALPHA", 40));
function worktreeLineHighlighted(state: State, row: number, unselected: number) {
  const screenRow = state.grid.rowText(row);
  const paneStart = screenRow.lastIndexOf("│") + 1;
  const gutter = screenRow.slice(paneStart).match(previewGutter)?.[0];
  if (gutter === undefined) return false;
  const start = paneStart + gutter.length;
  const selected = state.grid.row(row);
  const plain = state.grid.row(unselected);
  return [start, start + 4].every((column) =>
    JSON.stringify(selected[column].style.backgroundColor) !==
    JSON.stringify(plain[column].style.backgroundColor)
  );
}
const diffStatus = (state: State) =>
  line(state, state.grid.size.rows - 2).split("│").at(-1)!.trim();
const diffFocused = (state: State) =>
  /^(?:HUN|LIN)(?:\s+\d+)?$/.test(diffStatus(state));
const original = (state: State, content: string, selected: string) =>
  body(state, content) &&
  cursorOn(state, selected) &&
  fileStatus(state, "origin.txt [+]");
const historicalSearches = new Map(
  [5, 17, 33].map((index) => {
    const marker = `BASELINE_ALPHA_${String(index).padStart(2, "0")}`;
    const number = index + 1;
    return [text(`/${marker}\r`), { number, row: `${number} ${marker}` }] as const;
  }),
);
let historicalSelection: { number: number; row: string } | undefined;
const historicalPreviewLineSelected = (
  state: State,
  selected: { number: number; row: string },
) =>
  commitFiles(state) &&
  previewDividers(state).length >= 2 &&
  diffStatus(state).match(/^NOR\s+(\d+)$/)?.[1] === String(selected.number) &&
  currentPreviewCursorOn(state, selected.row);
const historicalPreviewRestored = (state: State) =>
  historicalSelection !== undefined &&
  historicalPreviewLineSelected(state, historicalSelection);
const historicalSourceOpened = (state: State) =>
  historicalSelection !== undefined && cursorVisible(state) &&
  line(state, state.cursor.position.row).trim() === historicalSelection.row &&
  line(state, state.grid.size.rows - 2).match(
    /^ NOR\s+.+\s{2,}1 sel\s+(\d+):1\s+UTF-8$/,
  )?.[1] === String(historicalSelection.number);

function mousePosition(screen: string[], marker: string): string | undefined {
  for (const [row, text] of screen.entries()) {
    const column = text.indexOf(marker);
    if (column >= 0) return `${column + 1};${row + 1}`;
  }
}

function doubleClickFile(screen: string[]) {
  const position = mousePosition(screen, "diff.txt");
  if (position === undefined) return [];
  return [
    text(`\x1b[<0;${position}M\x1b[<0;${position}m`.repeat(2)),
  ];
}

function dragReplacements(screen: string[]) {
  const start = mousePosition(screen, "WORKTREE_BETA_35");
  const end = mousePosition(screen, "WORKTREE_BETA_36");
  if (start === undefined || end === undefined) return [];
  return [text(`\x1b[<0;${start}M\x1b[<32;${end}M\x1b[<0;${end}m`)];
}

const exploration = explore([
  {
    name: "origin-ready",
    action: resize(100, 30),
    reached: (state) => body(state, "abcdef"),
  },
  {
    name: "unsaved-origin-inserted",
    action: text(`iUNSAVED_${escape}`),
    reached: (state) => original(state, "UNSAVED_abcdef", "_"),
  },
  {
    name: "unsaved-origin-selected",
    action: text("ggll"),
    reached: (state) => original(state, "UNSAVED_abcdef", "S"),
  },
  { name: "files-opened", action: text(":files\r"), reached: files },
  {
    name: "double-click-moves-from-the-clicked-file",
    action: doubleClickFile,
    reached: (state) =>
      files(state) &&
      rows(state).some((row) => row.split("│").at(-1)?.trim() === "abcdef"),
  },
  {
    name: "files-help-opened",
    action: text("?"),
    reached: (state) => help(state, "Files"),
  },
  {
    name: "files-help-resized",
    action: [resize(82, 24), resize(118, 38)],
    reached: (state) =>
      help(state, "Files") && [82, 118].includes(state.grid.size.columns),
  },
  {
    name: "files-help-scrolled",
    action: [text("\x04\x04\x04\x04"), text("j".repeat(48))],
    reached: (state) =>
      help(state, "Files") &&
      exactRow(state, "Global") &&
      line(state, 2) !==
        '"                    Choose the register for the next command',
  },
  {
    name: "files-help-restored",
    action: text("gg"),
    reached: (state) =>
      help(state, "Files") &&
      line(state, 2) ===
        '"                    Choose the register for the next command',
  },
  { name: "files-help-closed", action: text(escape), reached: files },
  {
    name: "changes-opened",
    action: text(":git\r"),
    reached: (state) => changes(state) && unstagedLineVisible(state, 1),
  },
  {
    name: "changes-preview-focused",
    action: text(":git.preview\r"),
    reached: (state) =>
      unstagedLineVisible(state, 1) &&
      currentPreviewCursorOn(state, fixtureLine("WORKTREE_BETA", 1)),
  },
  {
    name: "diff-line-selection",
    action: text("x"),
    reached: (state) => {
      const { row } = state.cursor.position;
      return (
        currentPreviewCursorOn(state, fixtureLine("WORKTREE_BETA", 1)) &&
        worktreeLineHighlighted(state, row, row + 1)
      );
    },
  },
  {
    name: "changes-preview-scrolled",
    action: text("ge"),
    reached: worktreeEndVisible,
  },
  {
    name: "changes-preview-resized",
    action: [resize(90, 26), resize(124, 40)],
    reached: (state) =>
      worktreeEndVisible(state) &&
      [90, 124].includes(state.grid.size.columns),
  },
  {
    name: "diff-help-opened",
    action: text(":help\r"),
    reached: (state) => help(state, "Git Diff Editor"),
  },
  {
    name: "diff-help-closed",
    action: text(escape),
    reached: worktreeEndVisible,
  },
  {
    name: "closing-live-preview-returns-to-changes",
    action: text(":quit\r"),
    reached: changesListFocused,
  },
  {
    name: "closing-changes-returns-to-files",
    action: text(":quit\r"),
    reached: files,
  },
  {
    name: "first-return-preserves-selection",
    action: text(":q\r"),
    reached: (state) => original(state, "UNSAVED_abcdef", "S"),
  },
  {
    name: "first-return-edited",
    action: text("r@"),
    reached: (state) => original(state, "UN@AVED_abcdef", "@"),
  },
  { name: "changes-reopened", action: text(":git\r"), reached: changes },
  {
    name: "history-opened",
    action: text(":git.page-history\r"),
    reached: (state) =>
      history(state) &&
      rows(state).some((row) =>
        /^[a-f0-9]{8} Terminal fixture baseline\s*│/.test(row),
      ),
  },
  {
    name: "commit-files-opened",
    action: text("\r"),
    reached: commitFiles,
  },
  {
    name: "active-history-tab-keeps-commit-files",
    action: text("\x172"),
    reached: commitFiles,
  },
  {
    name: "changes-from-commit-files",
    action: text(":git.commit-files.page-changes\r"),
    reached: changes,
  },
  {
    name: "history-restores-commit-files",
    action: text(":git.page-history\r"),
    reached: commitFiles,
  },
  {
    name: "active-history-command-keeps-commit-files",
    action: text(":git.commit-files.page-history\r"),
    reached: commitFiles,
  },
  {
    name: "commit-preview-focused",
    action: text(":git.commit-files.preview\r"),
    reached: (state) =>
      currentPreviewLineVisible(state, fixtureLine("BASELINE_ALPHA", 1)) &&
      diffFocused(state),
  },
  {
    name: "historical-source-line-selected",
    action: [...historicalSearches.keys()],
    reached: (state, action) => {
      const selected = historicalSearches.get(action);
      if (
        selected === undefined ||
        !historicalPreviewLineSelected(state, selected)
      ) {
        return false;
      }
      historicalSelection = selected;
      return true;
    },
  },
  {
    name: "historical-source-opens-at-the-selected-line",
    action: text("g "),
    reached: historicalSourceOpened,
  },
  {
    name: "closing-historical-source-restores-preview-focus",
    action: text(":q\r"),
    reached: historicalPreviewRestored,
  },
  {
    name: "commit-preview-resized",
    action: [resize(86, 25), resize(120, 36)],
    reached: (state) =>
      historicalPreviewRestored(state) &&
      [86, 120].includes(state.grid.size.columns),
  },
  {
    name: "files-from-commit-preview",
    action: text(":files\r"),
    reached: files,
  },
  {
    name: "closing-files-returns-to-historical-preview",
    action: text(":quit\r"),
    reached: historicalPreviewRestored,
  },
  {
    name: "closing-historical-preview-returns-to-commit-files",
    action: text(":q\r"),
    reached: (state) => commitFiles(state) && !cursorVisible(state),
  },
  {
    name: "closing-commit-files-returns-to-history",
    action: text(":q\r"),
    reached: history,
  },
  {
    name: "second-return-preserves-selection",
    action: text(":quit\r"),
    reached: (state) => original(state, "UN@AVED_abcdef", "@"),
  },
  {
    name: "second-return-edited",
    action: text("r#"),
    reached: (state) => original(state, "UN#AVED_abcdef", "#"),
  },
  {
    name: "changes-reopened-for-staging",
    action: text(":git\r"),
    reached: (state) => changesListFocused(state) && unstagedLineVisible(state, 1),
  },
  {
    name: "staging-preview-focused",
    action: text(":git.preview\r"),
    reached: (state) => changes(state) && currentPreviewCursorPane(state) !== undefined,
  },
  {
    name: "unstaged-replacements-visible",
    action: text("ge"),
    reached: (state) =>
      worktreeEndVisible(state) &&
      currentPreviewLineVisible(state, fixtureLine("WORKTREE_BETA", 36)) &&
      currentPreviewLineVisible(state, fixtureLine("WORKTREE_BETA", 37)),
  },
  {
    name: "mouse-selected-replacements",
    action: dragReplacements,
    reached: (state) => {
      const { row } = state.cursor.position;
      return (
        currentPreviewCursorOn(state, fixtureLine("WORKTREE_BETA", 37)) &&
        row >= 2 && worktreeLineHighlighted(state, row - 1, row - 2)
      );
    },
  },
  {
    name: "configured-command-stages-selected-replacements",
    action: text("\x07a"),
    reached: (state) =>
      indexPreviewLineVisible(state, fixtureLine("WORKTREE_BETA", 36)) &&
      indexPreviewLineVisible(state, fixtureLine("WORKTREE_BETA", 37)),
  },
  {
    name: "closing-staged-preview-returns-to-changes",
    action: text(":quit\r"),
    reached: changesListFocused,
  },
  {
    name: "closing-changes-restores-the-edited-file",
    action: text(":quit\r"),
    reached: (state) => original(state, "UN#AVED_abcdef", "#"),
  },
  {
    name: "origin-saved",
    action: text(":w\r"),
    reached: (state) =>
      body(state, "UN#AVED_abcdef") && fileStatus(state, "origin.txt"),
  },
  {
    name: "closed-normally",
    action: text(":q\r"),
    reached: (state) => state.exitStatus?.code === 0,
  },
]);

const journey = exploration.journey;
export const drive = exploration.drive;
export const completesJourney = eventually(
  () => journey.current.completed,
).within(30, "seconds");
export const exitsOnlyAfterSaving = always(
  now(() => !journey.current.exited || journey.current.completed),
);
