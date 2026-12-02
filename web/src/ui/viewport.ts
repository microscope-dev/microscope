import { createSignal, onSettled } from "solid-js";

/** The plan's three layouts: desktop ≥ 1024px, tablet 640–1023px, phone < 640px. */
export type FormFactor = "desktop" | "tablet" | "phone";

const DESKTOP = "(width >= 1024px)";
const TABLET = "(width >= 640px)";

function current(): FormFactor {
  if (matchMedia(DESKTOP).matches) {
    return "desktop";
  }
  return matchMedia(TABLET).matches ? "tablet" : "phone";
}

/** The current form factor, updated as the window crosses a breakpoint. */
export function useFormFactor(): () => FormFactor {
  const [factor, setFactor] = createSignal<FormFactor>(current());
  const update = () => setFactor(current());
  onSettled(() => {
    const queries = [matchMedia(DESKTOP), matchMedia(TABLET)];
    for (const query of queries) {
      query.addEventListener("change", update);
    }
    return () => {
      for (const query of queries) {
        query.removeEventListener("change", update);
      }
    };
  });
  return factor;
}
