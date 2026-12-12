// @ts-check
// Draws a chess position: 64 squares from a1 to h8, each empty or holding a piece.

// Draw the pieces even on systems without a chess font.
const PIECES = {
  King: "M20 4V13 M16 8H24 M13 27C0 10 14 9 20 16C26 9 40 10 27 27Z M20 16V27",
  Queen: "M12 27L6 10L15 18L20 6L25 18L34 10L28 27Z",
  Rook: "M12 27L14 16L10 13V7H15V11H18V7H22V11H25V7H30V13L26 16L28 27Z M14 16H26",
  Bishop: "M13 27Q19 23 14 20Q9 14 20 5L23 8L18 16L25 10Q30 15 26 20Q21 23 27 27Z",
  Knight: "M11 27Q22 22 20 16L10 21L7 17L16 8L15 4L22 7Q31 9 29 27Z M16 12H19",
  Pawn: "M13 27Q18 23 17 19A6 6 0 1 1 23 19Q22 23 27 27Z",
};
const SIZE = 40;

microscope.draw(({ squares, turn }, { previous, paths }) => {
  const shapes = [];
  for (let square = 0; square < 64; square++) {
    const file = square % 8;
    const rank = Math.floor(square / 8);
    const x = file * SIZE;
    const y = (7 - rank) * SIZE;
    const name = "abcdefgh"[file] + (rank + 1);
    const piece = squares[square];
    const moved = previous !== null && !microscope.same(previous.squares[square], piece);
    shapes.push(microscope.rect({
      x, y, width: SIZE, height: SIZE,
      fill: (file + rank) % 2 === 1 ? "#f0d9b5" : "#b58863",
      stroke: moved ? microscope.theme.changed : undefined,
      strokeWidth: 3,
      title: piece.variant === "Some"
        ? `${name}: ${piece.value.color.name} ${piece.value.kind.name}`
        : name,
      select: paths.squares === null ? undefined : `${paths.squares}[${square}]`,
    }));
    if (piece.variant === "Some") {
      const { color, kind } = piece.value;
      const white = color.name === "White";
      shapes.push(microscope.group({
        x, y,
        shapes: [microscope.path({
          d: `${PIECES[kind.name]} M12 27H28L31 33H9Z`,
          fill: white ? "#fff" : "#20222b", stroke: white ? "#20222b" : "#fff", strokeWidth: 1.5,
        })],
      }));
    }
  }
  return microscope.visualization({ width: 8 * SIZE, height: 8 * SIZE, shapes, caption: `${turn.name} to move` });
});
