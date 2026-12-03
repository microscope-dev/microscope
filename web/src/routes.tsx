import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

import { NotFound, Placeholder, Redirect } from "./pages/Placeholder";
import type { Products } from "./product";

// Sign-in pages are their own chunks, so the shell's first load stays inside the JS budget.
const Login = lazy(() => import("./auth/Login"), { export: "Login" });
const Signup = lazy(() => import("./auth/Signup"), { export: "Signup" });
const ConfirmEmail = lazy(() => import("./auth/EmailLinks"), { export: "ConfirmEmail" });
const LoginLink = lazy(() => import("./auth/EmailLinks"), { export: "LoginLink" });
const ResetPassword = lazy(() => import("./auth/EmailLinks"), { export: "ResetPassword" });
const Sso = lazy(() => import("./auth/Sso"), { export: "Sso" });
const SignedIn = lazy(() => import("./auth/Sso"), { export: "SignedIn" });
const CliLogin = lazy(() => import("./auth/CliLogin"), { export: "CliLogin" });

/**
 * Every page: the shell's own sign-in pages, then each product's table under its base. In
 * local mode the shell shows Page not found for cloud-only pages.
 */
export function appRoutes(products: Products): RouteDefinition[] {
  return [
    { path: "/", component: () => <Redirect to="/app" /> },

    { path: "/app/login", component: Login },
    { path: "/app/signup", component: Signup },
    { path: "/app/confirm-email", component: ConfirmEmail },
    { path: "/app/login-link", component: LoginLink },
    { path: "/app/reset-password", component: ResetPassword },
    { path: "/app/signed-in", component: SignedIn },
    { path: "/app/sso", component: Sso },
    { path: "/app/cli-login", component: CliLogin },
    { path: "/app/join", component: () => <Placeholder title="Join a session" epic={6} /> },

    // The router takes a lazy table's thunk as-is and caches its answer by the thunk.
    ...products.list.map((product) => ({ path: product.base, children: product.routes })),

    { path: "*rest", component: NotFound },
  ];
}
