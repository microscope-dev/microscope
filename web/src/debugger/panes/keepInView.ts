/**
 * Scrolls an element into view, and back whenever something that loads around it pushes it out,
 * until the person clicks, scrolls, or types. Returns a function that stops.
 */
export function keepInView(element: HTMLElement): () => void {
  const top = () => element.getBoundingClientRect().top;
  const show = () => element.scrollIntoView({ block: "nearest" });
  const observer = new IntersectionObserver(
    (entries) => {
      if ((entries.at(-1)?.intersectionRatio ?? 1) === 1) {
        return;
      }
      const before = top();
      show();
      // The observer only reports changes, so it would miss a push back out before it next
      // looks. Observing again asks for a fresh report. One too tall to fit stops moving.
      if (top() !== before) {
        observer.unobserve(element);
        observer.observe(element);
      }
    },
    { threshold: [0, 1] },
  );
  const input = new AbortController();
  const stop = () => {
    observer.disconnect();
    input.abort();
  };

  for (const type of ["pointerdown", "wheel", "keydown"]) {
    window.addEventListener(type, stop, { capture: true, passive: true, signal: input.signal });
  }
  show();
  observer.observe(element);
  return stop;
}
