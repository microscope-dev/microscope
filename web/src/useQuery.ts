import { useLocation, useNavigate } from "@solidjs/router";
import { createMemo } from "solid-js";

import { decode, type Decoded, encode, type Schema } from "./url";

type Values<S extends Schema> = Decoded<S>;

/**
 * A page's query parameters as typed, reactive state. Setting values pushes a history entry, so
 * Back undoes a filter change; pass replace for changes that should not, such as typing.
 */
export function useQuery<S extends Schema>(
  schema: S,
): [() => Values<S>, (values: Partial<Values<S>>, options?: { replace?: boolean }) => void] {
  const location = useLocation();
  const navigate = useNavigate();
  const values = createMemo(() => decode(schema, location.search));
  const set = (next: Partial<Values<S>>, options?: { replace?: boolean }) => {
    const search = encode(schema, next, location.search);
    if (search !== location.search) {
      navigate(`${location.pathname}${search}${location.hash}`, {
        replace: options?.replace ?? false,
        scroll: false,
      });
    }
  };
  return [values, set];
}
