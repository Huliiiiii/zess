import { always, eventually, now } from "@antithesishq/bombadil";
import type { State } from "@antithesishq/bombadil/terminal";
import {
  body,
  explore,
  line,
  resize,
  rows,
  text,
} from "./common.ts";

const panes = (state: State): string[] =>
  line(state, 0).split("│").map((pane) => pane.trimEnd());
const has = (state: State, value: string) =>
  rows(state).some((row) => row.includes(value));
function cursorOnLine(state: State, marker: string) {
  const { row, column } = state.cursor.position;
  const cells = state.grid.row(row);
  if (!line(state, row).includes(marker) || column + 1 >= cells.length) return false;
  return state.cursor.visible ||
    JSON.stringify(cells[column].style.backgroundColor) !==
      JSON.stringify(cells[column + 1].style.backgroundColor);
}
const projectDiff = (state: State) =>
  has(state, "HISTORICAL_BETA_05") &&
  has(state, "WORKTREE_DELTA_05") &&
  !has(state, "STAGED_GAMMA_05");

// Watch the unselected line so selection and cursor colors cannot mask the refresh.
function secondLineBackground(state: State) {
  const screen = rows(state);
  const row = screen.findIndex((content) => content.includes("STAGED_FAR_31"));
  if (row < 0) return undefined;
  const column = screen[row].indexOf("STAGED_FAR_31") - 5;
  return JSON.stringify(state.grid.row(row)[column].style.backgroundColor);
}

let stagedRows: number[] = [];
let stagedBackground: string | undefined;

function historicalReplacementSplit(state: State) {
  const split = panes(state);
  const left = rows(state).some((row) => {
    const columns = row.split("│");
    return columns.length >= 3 && columns.at(-2)?.includes("BASELINE_ALPHA_05");
  });
  const right = rows(state).some((row) => {
    const columns = row.split("│");
    return columns.length >= 2 && columns.at(-1)?.includes("HISTORICAL_BETA_05");
  });
  return (
    split.length >= 3 &&
    left &&
    right &&
    historicalReplacementHighlighted(state) &&
    /\b(?:HUN|LIN)\b/.test(line(state, state.grid.size.rows - 2))
  );
}

function historicalReplacementHighlighted(state: State) {
  const oldRow = rows(state).findIndex((row) => row.includes("BASELINE_ALPHA_05"));
  const newRow = rows(state).findIndex((row) => row.includes("HISTORICAL_BETA_05"));
  if (oldRow < 0 || newRow < 0) return false;
  const inlineChange = (row: number, marker: string) => {
    const column = line(state, row).indexOf(marker);
    const cells = state.grid.row(row);
    return (
      column > 5 &&
      JSON.stringify(cells[column + 2].style.backgroundColor) !==
        JSON.stringify(cells[column - 5].style.backgroundColor)
    );
  };
  return inlineChange(oldRow, "BASELINE_ALPHA_05") &&
    inlineChange(newRow, "HISTORICAL_BETA_05");
}

function clickOldSide(screen: string[]) {
  for (const [row, content] of screen.entries()) {
    const column = content.indexOf("BASELINE_ALPHA_05");
    if (column >= 0) {
      const position = `${column + 1};${row + 1}`;
      return [text(`\x1b[<0;${position}M\x1b[<0;${position}m`)];
    }
  }
  return [];
}

const exploration = explore([
  {
    name: "origin-ready",
    action: resize(200, 32),
    reached: (state) => body(state, "abcdef"),
  },
  {
    name: "project-diff-opened",
    action: text(" gg"),
    reached: projectDiff,
  },
  {
    name: "overlap-focused",
    action: text("\r}"),
    reached: (state) => {
      if (!cursorOnLine(state, "WORKTREE_DELTA_05")) return false;
      const screen = rows(state);
      stagedRows = ["STAGED_FAR_30", "STAGED_FAR_31"].map((marker) =>
        screen.findIndex((row) => row.includes(marker)),
      );
      return stagedRows[0] >= 0 && stagedRows[1] === stagedRows[0] + 1;
    },
  },
  {
    name: "overlap-staged-and-visible-hunk-kept-in-place",
    action: text(" ga"),
    reached: (state) =>
      cursorOnLine(state, "STAGED_FAR_30") &&
      state.cursor.position.row === stagedRows[0] &&
      line(state, stagedRows[1]).includes("STAGED_FAR_31"),
  },
  {
    name: "one-line-selected",
    action: text("x"),
    reached: (state) => {
      const { row, column } = state.cursor.position;
      const marker = "STAGED_FAR_30";
      if (!cursorOnLine(state, marker)) return false;
      if (column < line(state, row).indexOf(marker) + marker.length - 1) return false;
      stagedBackground = secondLineBackground(state);
      return stagedBackground !== undefined;
    },
  },
  {
    name: "staged-selection-ready",
    action: text(" g"),
    // A prefix keeps its original bindings. Once its menu appears, cancel
    // with an unbound Ctrl-G and reopen it to observe the published Index.
    wait: (screen) => screen.some((row) => row.includes("Unstage hunk"))
      ? text("\x07 g")
      : undefined,
    reached: (state) => has(state, "Stage or unstage lines"),
  },
  {
    name: "selected-hunk-unstaged-in-place",
    action: text("u"),
    reached: (state) => {
      const background = secondLineBackground(state);
      return cursorOnLine(state, "STAGED_FAR_30") &&
        background !== undefined && background !== stagedBackground;
    },
  },
  {
    name: "last-hunk-focused",
    action: text("}"),
    reached: (state) => cursorOnLine(state, "WORKTREE_LAST_50"),
  },
  {
    name: "git-sidebar-refocused",
    action: text(":git.sidebar.focus\r"),
    reached: (state) =>
      panes(state)[0].includes("diff.txt") &&
      !cursorOnLine(state, "WORKTREE_LAST_50"),
  },
  {
    name: "history-opened",
    action: text("H"),
    reached: (state) => has(state, "Replace historical lines"),
  },
  {
    name: "historical-commit-files-opened",
    action: text("\r"),
    reached: (state) => has(state, "Commit ›") && has(state, "HISTORICAL_BETA_05"),
  },
  {
    name: "historical-preview-defaults-to-split",
    action: text(":git.commit-files.preview\r"),
    reached: historicalReplacementSplit,
  },
  {
    name: "historical-preview-unified-layout",
    action: text(" gv"),
    reached: (state) =>
      ["BASELINE_ALPHA_05", "HISTORICAL_BETA_05"].every((marker) =>
        rows(state).some((row) => row.split("│").at(-1)?.includes(marker)),
      ),
  },
  {
    name: "historical-preview-split-layout-restored",
    action: text(" gs"),
    reached: historicalReplacementSplit,
  },
  {
    name: "historical-old-side-focused",
    action: clickOldSide,
    reached: (state) => {
      if (!cursorOnLine(state, "BASELINE_ALPHA_05")) return false;
      const dividers = [...state.grid.rowText(state.cursor.position.row)]
        .flatMap((cell, column) => (cell === "│" ? [column] : []));
      return (
        dividers.length >= 2 &&
        state.cursor.position.column > dividers[dividers.length - 2] &&
        state.cursor.position.column < dividers[dividers.length - 1]
      );
    },
  },
  {
    name: "historical-old-side-opens-parent-version",
    action: text("g "),
    reached: (state) =>
      cursorOnLine(state, "BASELINE_ALPHA_05") &&
      !has(state, "HISTORICAL_BETA_05") &&
      /diff\.txt@[0-9a-f]{8}/.test(line(state, state.grid.size.rows - 2)),
  },
  {
    name: "closed-normally",
    action: text(":exit\r"),
    reached: (state) => state.exitStatus?.code === 0,
  },
]);

const journey = exploration.journey;
export const drive = exploration.drive;
export const completesJourney = eventually(
  () => journey.current.completed,
).within(30, "seconds");
export const exitsOnlyAfterGitFlow = always(
  now(() => !journey.current.exited || journey.current.completed),
);
