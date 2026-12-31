import { always, eventually, now } from "@antithesishq/bombadil";
import type { State } from "@antithesishq/bombadil/terminal";
import {
  body,
  escape,
  explore,
  fileStatus,
  line,
  resize,
  rows,
  text,
} from "./common.ts";

const status = (state: State) => line(state, state.grid.size.rows - 2);
const fileAndScratch = (state: State) =>
  /^ *1 abcdef +│ *1$/.test(line(state, 0)) &&
  /origin\.txt.*│.*\[scratch\]/.test(status(state));
const comparison = (state: State) =>
  rows(state).some((row) => /1 abcdef +│.*1 Xbcdef$/.test(row));
const editedOrigin = (state: State) =>
  body(state, "Xbcdef") && fileStatus(state, "origin.txt [+]");

const exploration = explore([
  {
    name: "origin-ready",
    action: resize(140, 30),
    reached: (state) => body(state, "abcdef"),
  },
  {
    name: "scratch-on-right",
    action: text(":vsplit\r:new\r"),
    reached: fileAndScratch,
  },
  {
    name: "origin-focused",
    action: text(":focus-left\r"),
    reached: (state) => status(state).startsWith(" NOR  origin.txt"),
  },
  {
    name: "git-reuses-both-panes",
    action: text(" gg"),
    reached: (state) =>
      /^ *M +diff\.txt +(?:\+40 +-40)?│ *diff\.txt/.test(line(state, 0)) &&
      !status(state).includes("[scratch]") &&
      rows(state).some((row) => row.includes("WORKTREE_BETA_00")),
  },
  {
    name: "closing-sidebar-restores-origin",
    action: text(":q\r"),
    reached: (state) =>
      status(state).startsWith(" NOR  origin.txt") &&
      line(state, 0).includes("diff.txt"),
  },
  {
    name: "closing-diff-restores-scratch",
    action: text(":focus-right\r:q\r"),
    reached: fileAndScratch,
  },
  {
    name: "closing-scratch-restores-copy",
    action: text(":q\r"),
    reached: (state) => /^ *1 abcdef +│ *1 abcdef$/.test(line(state, 0)),
  },
  {
    name: "original-pane-remains",
    action: text(":q\r"),
    reached: (state) => body(state, "abcdef"),
  },
  {
    name: "unsaved-origin",
    action: text("rX"),
    reached: editedOrigin,
  },
  {
    name: "file-comparison-visible",
    action: text(":git.diff\r"),
    reached: comparison,
  },
  {
    name: "commit-message-opened",
    action: text(":git commit\r"),
    reached: (state) => status(state).includes("COMMIT_EDITMSG"),
  },
  {
    name: "unedited-message-returns-to-comparison",
    action: text("\x0f"),
    reached: comparison,
  },
  {
    name: "unedited-message-resumed",
    action: text("\t"),
    reached: (state) => status(state).includes("COMMIT_EDITMSG"),
  },
  {
    name: "commit-message-edited",
    action: text(`iUpdate diff fixture${escape}`),
    reached: (state) =>
      body(state, "Update diff fixture") &&
      fileStatus(state, ".git/COMMIT_EDITMSG [+]"),
  },
  {
    name: "unsaved-message-returns-to-comparison",
    action: text("\x0f"),
    reached: comparison,
  },
  {
    name: "unsaved-message-resumed",
    action: text("\t"),
    reached: (state) =>
      body(state, "Update diff fixture") &&
      fileStatus(state, ".git/COMMIT_EDITMSG [+]"),
  },
  {
    name: "commit-message-saved",
    action: text(":w\r"),
    reached: (state) =>
      body(state, "Update diff fixture") &&
      fileStatus(state, ".git/COMMIT_EDITMSG"),
  },
  {
    name: "saved-message-returns-to-comparison",
    action: text("\x0f"),
    reached: comparison,
  },
  {
    name: "saved-message-resumed",
    action: text("\t"),
    reached: (state) =>
      body(state, "Update diff fixture") &&
      fileStatus(state, ".git/COMMIT_EDITMSG"),
  },
  {
    name: "commit-restores-file-comparison",
    action: text(":wq\r"),
    reached: (state) =>
      comparison(state) &&
      line(state, state.grid.size.rows - 1).includes("] Update diff fixture"),
  },
  {
    name: "closing-comparison-restores-unsaved-origin",
    action: text(":q\r"),
    reached: editedOrigin,
  },
  {
    name: "closed-normally",
    action: text(":q!\r"),
    reached: (state) => state.exitStatus?.code === 0,
  },
]);

const journey = exploration.journey;
export const drive = exploration.drive;
export const completesJourney = eventually(
  () => journey.current.completed,
).within(30, "seconds");
export const exitsOnlyAfterReturning = always(
  now(() => !journey.current.exited || journey.current.completed),
);
