import { render } from "@solidjs/web";

function App() {
  return <main>Hello, world!</main>;
}

const root = document.querySelector("#root");
if (root) {
  render(() => <App />, root);
}
