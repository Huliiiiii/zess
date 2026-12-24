import { always, eventually, now } from "@antithesishq/bombadil";
import type { State } from "@antithesishq/bombadil/terminal";
import { body, explore, line, resize, rows, text } from "./common.ts";

const oldImpl = "impl<B, K: InputRecord> RegisterParameters<B> for K";
const newImpl = "impl<I, K: InputRecord> RegisterParameters<I> for K";
const oldStatement = "        let statement = NamedStatement::new(self.handle, self.lease);";
const newStatement = "        let statement = NamedStatement::new(self.handle, self.lease, sql);";
const oldCommitLines = [
  "            tx_repo",
  "                .commit()",
  "                .await",
  '                .db_context("commit correction submission")?;',
];
const newCommitLines = [
  "        tx_repo",
  "            .commit()",
  "            .await",
  '            .db_context("commit correction submission")?;',
];

function highlightsParameters(state: State, row: number, source: string) {
  const start = line(state, row).indexOf(source);
  if (start < 0) return false;
  const cells = state.grid.row(row);
  const background = (offset: number) =>
    JSON.stringify(cells[start + offset].style.backgroundColor);
  const first = source.indexOf("<") + 1;
  const second = source.lastIndexOf("<") + 1;
  const word = background(first);
  const rest = background(0);
  return (
    word !== rest &&
    [...source].every(
      (_, offset) =>
        background(offset) === (offset === first || offset === second ? word : rest),
    )
  );
}

function alignedImpl(state: State) {
  const screen = rows(state);
  const row = screen.findIndex((text) => text.includes(oldImpl));
  if (row < 3) return false;
  const [comments, firstAdded, secondAdded, implementations] = screen
    .slice(row - 3, row + 1)
    .map((text) => text.split("│").slice(1));
  return (
    comments[0]?.includes("// Quantify the borrow") &&
    comments[1]?.includes("// Quantify over field borrows") &&
    firstAdded[0]?.trim() === "" &&
    firstAdded[1]?.includes("// Since") &&
    secondAdded[0]?.trim() === "" &&
    secondAdded[1]?.includes("// require") &&
    implementations[0]?.includes(oldImpl) &&
    implementations[1]?.includes(newImpl) &&
    highlightsParameters(state, row, oldImpl) &&
    highlightsParameters(state, row, newImpl)
  );
}

function alignmentCallsVisible(state: State) {
  const screen = rows(state);
  const statementVisible = screen.some((rendered) => {
    const panes = rendered.split("│").slice(1);
    return panes[0]?.includes(oldStatement) && panes[1]?.includes(newStatement);
  });
  if (!statementVisible) return false;

  const pairedCommitRows = oldCommitLines.map((oldLine, index) =>
    screen.findIndex((rendered) => {
      const panes = rendered.split("│").slice(1);
      return panes[0]?.includes(oldLine) && panes[1]?.includes(newCommitLines[index]);
    }),
  );
  if (pairedCommitRows.some((row) => row < 0)) return false;

  const background = (row: number, column: number) =>
    JSON.stringify(state.grid.row(row)[column]?.style.backgroundColor);
  const starts = pairedCommitRows.map((row, index) =>
    line(state, row).indexOf(oldCommitLines[index]),
  );
  if (starts.some((start) => start < 0 || start !== starts[0])) return false;

  const indentBackground = background(pairedCommitRows[0], starts[0] + 8);
  return pairedCommitRows.every((row, index) => {
    const source = oldCommitLines[index];
    const start = starts[index];
    const commonBackground = background(row, start + 7);
    const firstUnchangedCodeCell = background(row, start + 12);
    return (
      indentBackground !== commonBackground &&
      indentBackground !== firstUnchangedCodeCell &&
      [8, 9, 10, 11].every((offset) => background(row, start + offset) === indentBackground) &&
      Array.from({ length: 8 }, (_, offset) => offset).every(
        (offset) => background(row, start + offset) === commonBackground,
      ) &&
      Array.from({ length: source.length - 12 }, (_, offset) => offset).every(
        (offset) => background(row, start + 12 + offset) === commonBackground,
      )
    );
  });
}

const exploration = explore([
  {
    name: "origin-ready",
    action: resize(280, 36),
    reached: (state) => body(state, "abcdef"),
  },
  {
    name: "aligned-impl",
    action: text(" gg"),
    reached: (state) => alignedImpl(state) && alignmentCallsVisible(state),
  },
  {
    name: "first-hunk-staged",
    action: text("\r ga"),
    reached: (state) => /^ *MM +parameters\.rs\s/.test(line(state, 0)),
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
export const exitsOnlyAfterStaging = always(
  now(() => !journey.current.exited || journey.current.completed),
);
