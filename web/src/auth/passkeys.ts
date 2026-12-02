import { isRecord, sendJson } from "../api";

/** Passkeys need WebAuthn, which every current browser has on a secure origin. */
export const passkeysSupported = () => typeof window.PublicKeyCredential === "function";

const fromB64 = (text: string): ArrayBuffer => {
  const binary = atob(text.replaceAll("-", "+").replaceAll("_", "/"));
  return Uint8Array.from(binary, (char) => char.codePointAt(0) ?? 0).buffer;
};

const toB64 = (bytes: ArrayBuffer): string =>
  btoa(String.fromCodePoint(...new Uint8Array(bytes)))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replace(/=+$/u, "");

const text = (value: unknown, what: string): string => {
  if (typeof value !== "string") {
    throw new TypeError(`services sent passkey options without ${what}`);
  }
  return value;
};

/** The browser's refusals, in words. A cancelled prompt is the common one. */
function refusal(error: unknown): unknown {
  if (error instanceof DOMException) {
    if (error.name === "NotAllowedError") {
      return new Error("No passkey was used. Try again when you are ready.");
    }
    if (error.name === "InvalidStateError") {
      return new Error("This device already has a passkey for your account.");
    }
    if (error.name === "SecurityError") {
      return new Error("Passkeys do not work on this address.");
    }
  }
  return error;
}

/** A name for a new passkey from what the browser says it runs on. */
export function deviceName(): string {
  const agent = navigator.userAgent;
  for (const [pattern, name] of [
    [/iPhone/u, "iPhone"],
    [/iPad/u, "iPad"],
    [/Android/u, "Android"],
    [/Macintosh|Mac OS X/u, "Mac"],
    [/Windows/u, "Windows"],
    [/CrOS/u, "Chromebook"],
    [/Linux/u, "Linux"],
  ] as const) {
    if (pattern.test(agent)) {
      return name;
    }
  }
  return "Passkey";
}

/** Makes a passkey on this device and adds it to the signed-in account. */
export async function addPasskey(name: string): Promise<void> {
  const options = await sendJson("POST", "/api/passkeys/register/start");
  if (!isRecord(options) || !isRecord(options.user) || !Array.isArray(options.excludeCredentials)) {
    throw new TypeError("services sent passkey options of an unexpected shape");
  }
  const user = options.user;
  const made = await navigator.credentials
    .create({
      publicKey: {
        ...(options as unknown as PublicKeyCredentialCreationOptions),
        challenge: fromB64(text(options.challenge, "a challenge")),
        user: {
          id: fromB64(text(user.id, "a user id")),
          name: text(user.name, "a user name"),
          displayName: text(user.displayName, "a display name"),
        },
        excludeCredentials: options.excludeCredentials.map((each: unknown) => ({
          type: "public-key" as const,
          id: fromB64(text(isRecord(each) ? each.id : undefined, "a credential id")),
        })),
      },
    })
    .catch((error: unknown) => {
      throw refusal(error);
    });
  if (made === null) {
    throw new Error("No passkey was made.");
  }
  const credential = made as PublicKeyCredential;
  const response = credential.response as AuthenticatorAttestationResponse;
  await sendJson("POST", "/api/passkeys/register/finish", {
    credential_id: toB64(credential.rawId),
    client_data_json: toB64(response.clientDataJSON),
    attestation_object: toB64(response.attestationObject),
    name,
  });
}

/** Signs in with a passkey on this device. services sets the session cookie. */
export async function signInWithPasskey(): Promise<void> {
  const options = await sendJson("POST", "/api/passkeys/sign-in/start");
  if (!isRecord(options)) {
    throw new TypeError("services sent passkey options of an unexpected shape");
  }
  const picked = await navigator.credentials
    .get({
      publicKey: {
        ...(options as unknown as PublicKeyCredentialRequestOptions),
        challenge: fromB64(text(options.challenge, "a challenge")),
      },
    })
    .catch((error: unknown) => {
      throw refusal(error);
    });
  if (picked === null) {
    throw new Error("No passkey was used. Try again when you are ready.");
  }
  const credential = picked as PublicKeyCredential;
  const response = credential.response as AuthenticatorAssertionResponse;
  await sendJson("POST", "/api/passkeys/sign-in/finish", {
    credential_id: toB64(credential.rawId),
    client_data_json: toB64(response.clientDataJSON),
    authenticator_data: toB64(response.authenticatorData),
    signature: toB64(response.signature),
    user_handle: response.userHandle ? toB64(response.userHandle) : null,
  });
}
