// The functions of an ES module, for functions.js.
export function library() { return 1; } // library
export const constant = () => { return 1; }; // constant
export class Exported {
  own() { return 1; } // own
}
export default function standard() { return 1; } // standard
