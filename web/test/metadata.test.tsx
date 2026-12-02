import { describe, expect, test } from "vitest";

import { readMetadata } from "../src/orgs/metadata";

const CERT = "MIIBszCCAVmgAwIBAgIUQ".padEnd(150, "A");

function metadata(parts: { entity?: string; key?: string; sso?: string; extra?: string } = {}) {
  const key =
    parts.key ??
    `<md:KeyDescriptor use="signing"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>
      ${CERT}
    </ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>`;
  const sso =
    parts.sso ??
    `<md:SingleSignOnService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST" Location="https://idp.example/post"/>
     <md:SingleSignOnService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-Redirect" Location="https://idp.example/sso"/>`;
  return `<?xml version="1.0"?>
<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata"
  xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ${parts.entity ?? 'entityID="https://idp.example/saml"'}>
  <md:IDPSSODescriptor protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol">
    ${key}${parts.extra ?? ""}
    ${sso}
  </md:IDPSSODescriptor>
</md:EntityDescriptor>`;
}

describe("SAML metadata", () => {
  test("reads the entity ID, the redirect sign-in URL, and the signing certificate", () => {
    const found = readMetadata(metadata());
    expect(found).toEqual({
      entityId: "https://idp.example/saml",
      ssoUrl: "https://idp.example/sso",
      certificates: [
        `-----BEGIN CERTIFICATE-----\n${CERT.slice(0, 64)}\n${CERT.slice(64, 128)}\n${CERT.slice(128)}\n-----END CERTIFICATE-----\n`,
      ],
    });
  });

  test("skips encryption keys and repeats", () => {
    const encryption = `<md:KeyDescriptor use="encryption"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>OTHER</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>`;
    const again = `<md:KeyDescriptor><ds:KeyInfo><ds:X509Data><ds:X509Certificate>${CERT}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>`;
    const found = readMetadata(metadata({ extra: encryption + again }));
    expect(typeof found === "string" ? found : found.certificates).toHaveLength(1);
  });

  test.each([
    ["", "Paste your identity provider's metadata XML first."],
    ["<md:EntityDescriptor", "That is not well-formed XML."],
    [
      "<html><body>Sign in</body></html>",
      "That XML is not SAML metadata: it has no EntityDescriptor.",
    ],
    [metadata({ entity: "" }), "That metadata has no entityID."],
    [metadata({ key: "" }), "That metadata has no signing certificate."],
    [
      metadata({
        sso: '<md:SingleSignOnService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST" Location="https://idp.example/post"/>',
      }),
      "That metadata has no HTTP-Redirect sign-in URL, which Microscope needs.",
    ],
  ])("refuses %#", (xml, why) => {
    expect(readMetadata(xml)).toBe(why);
  });

  test("more than two certificates are refused", () => {
    const keys = ["A", "B", "C"]
      .map(
        (each) =>
          `<md:KeyDescriptor use="signing"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>${each}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>`,
      )
      .join("");
    expect(readMetadata(metadata({ key: keys }))).toMatch(/more than two/u);
  });
});
