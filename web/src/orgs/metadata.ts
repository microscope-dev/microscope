/** What services needs from an identity provider, read from its SAML metadata. */
export interface IdpDetails {
  entityId: string;
  ssoUrl: string;
  certificates: string[];
}

const MD = "urn:oasis:names:tc:SAML:2.0:metadata";
const DS = "http://www.w3.org/2000/09/xmldsig#";
const REDIRECT = "urn:oasis:names:tc:SAML:2.0:bindings:HTTP-Redirect";

/** services takes one signing certificate, or two while the provider rotates keys. */
const MAX_CERTIFICATES = 2;

/**
 * Reads an IdP's metadata XML. Returns the details, or a sentence saying what is wrong with it.
 * services checks everything again; this only saves people copying three fields by hand.
 */
export function readMetadata(xml: string): IdpDetails | string {
  if (xml.trim() === "") {
    return "Paste your identity provider's metadata XML first.";
  }
  const doc = new DOMParser().parseFromString(xml, "application/xml");
  if (doc.querySelector("parsererror") !== null) {
    return "That is not well-formed XML.";
  }
  const entities = doc.getElementsByTagNameNS(MD, "EntityDescriptor");
  if (entities.length !== 1) {
    return entities.length === 0
      ? "That XML is not SAML metadata: it has no EntityDescriptor."
      : "That metadata describes more than one provider. Paste just yours.";
  }
  const entity = entities[0];
  const idps = entity?.getElementsByTagNameNS(MD, "IDPSSODescriptor");
  const idp = idps?.[0];
  if (!entity || !idp || idps.length !== 1) {
    return "That metadata has no identity provider (IDPSSODescriptor) in it.";
  }
  const entityId = entity.getAttribute("entityID")?.trim() ?? "";
  if (entityId === "") {
    return "That metadata has no entityID.";
  }
  const sso = [...idp.getElementsByTagNameNS(MD, "SingleSignOnService")].find(
    (each) => each.getAttribute("Binding") === REDIRECT,
  );
  const ssoUrl = sso?.getAttribute("Location")?.trim() ?? "";
  if (ssoUrl === "") {
    return "That metadata has no HTTP-Redirect sign-in URL, which Microscope needs.";
  }
  const certificates: string[] = [];
  for (const key of idp.getElementsByTagNameNS(MD, "KeyDescriptor")) {
    const use = key.getAttribute("use");
    if (use !== null && use !== "signing") {
      continue;
    }
    for (const cert of key.getElementsByTagNameNS(DS, "X509Certificate")) {
      const body = (cert.textContent ?? "").replaceAll(/\s+/gu, "");
      if (body !== "" && !certificates.includes(body)) {
        certificates.push(body);
      }
    }
  }
  if (certificates.length === 0) {
    return "That metadata has no signing certificate.";
  }
  if (certificates.length > MAX_CERTIFICATES) {
    return "That metadata lists more than two signing certificates. Enter the current ones by hand.";
  }
  return { entityId, ssoUrl, certificates: certificates.map((body) => pem(body)) };
}

function pem(body: string): string {
  const lines = body.match(/.{1,64}/gu) ?? [];
  return ["-----BEGIN CERTIFICATE-----", ...lines, "-----END CERTIFICATE-----", ""].join("\n");
}
