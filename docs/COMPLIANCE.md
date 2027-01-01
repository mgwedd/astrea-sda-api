# Compliance notes: FedRAMP and DoD

**Nothing here is authorized, certified or assessed.** There is no ATO, FedRAMP authorization, DoD provisional authorization or
third-party assessment of this software. These notes help you write your own system security plan. "Configured" means that the files in
`deploy/` contain the setting. It has been checked statically, not on a running system.

## Targets

The layout is meant to support these. Your authorizing official decides whether it does.

| Target | Start with | Decide first |
| --- | --- | --- |
| FedRAMP Moderate | Any of the cloud modules, in a region that is in your boundary | Are all services in the module authorized at that level? |
| FedRAMP High | AWS GovCloud, Azure Government, or Google Cloud Assured Workloads | The same, and the cryptography gap below |
| DoD IL4, IL5 | As for High, with private endpoints only; or RKE2 on site | Connection through your cloud access point, isolation rules, STIGs |
| Classified or disconnected | [RKE2 on site](../deploy/k3s/README.md) | Not covered by these notes beyond the air-gapped install |

Examples: `govcloud.tfvars.example`, `azure-government.tfvars.example` and `assured-workloads.tfvars.example` in
[deploy/terraform/envs](../deploy/terraform/README.md). For Google Cloud you create the Assured Workloads folder first. Terraform does not
check service authorizations; the providers' lists change, so check them yourself.

## Known gaps

**Application**

1. **Cryptography is not FIPS 140 validated.** Access tokens are signed by `jsonwebtoken` 10 with the `aws_lc_rs` feature (`Cargo.toml`). That
   dependency is `aws-lc-rs` without its `fips` feature: a non-FIPS AWS-LC build, not the FIPS 140 validated module. TLS to PostgreSQL uses `ring`
   through rustls (`sqlx` `runtime-tokio-rustls`). TLS to Redis uses the image's OpenSSL (`tokio-native-tls`). Passwords are hashed with Argon2id,
   which is not a FIPS-approved algorithm. FIPS nodes and endpoints do not change this.
2. **No multi-factor or federated sign-in** (PIV, CAC, OIDC, SAML). Tokens can be bound to a client certificate that your proxy verifies.
3. **No account management.** Accounts are created by sign-up or at startup, and changed or removed in SQL. There is no expiry, inactivity
   lockout, forced password change or review report.
4. **Tokens cannot be revoked**, and keys cannot be rotated gradually. A removed user keeps access until the token expires (one hour by
   default). Replacing the key ends all sessions.
5. **Login lockout is per process.** With *n* replicas an account gets up to *n* times ten attempts from one address. An assertion is spent once in
   Postgres when that is the account store, otherwise once in Redis when `REDIS_URL` is set, and in the process only when neither is.
6. **Audit events go to standard output only**, with the log target `astrea::audit`. They cover sign-in, lockout, sign-up, token exchange, rejected
   tokens and denied actions, and they include the client address. They do not cover changes to catalogue data. `LOG_FORMAT=json` writes one JSON
   object per line; the default is text.
7. **No sign-in banner** (AC-8).
8. **No SBOM and no signed images.**

**Platform**

9. AWS and Azure: container output, and with it the audit events, is not shipped until you install a log agent. Google Cloud collects it.
10. Traffic from the load balancer to the pods is plain HTTP inside the private network. Bundled PostgreSQL and Redis use plain TCP inside the
    cluster. Where SC-8 applies there, encrypt pod traffic in the network layer and use external stores.
11. Google Cloud: the service does not verify the certificate of Memorystore.
12. Azure Government: Redis runs in the cluster, Key Vault accepts connections from any network, and the Gateway API add-on is unconfirmed.
13. AWS: EKS add-on pods may run on non-FIPS nodes.
14. RKE2: only the Canal network plugin is built for FIPS. The FIPS status of its Traefik ingress is not confirmed; ask the vendor, or
    terminate TLS on a validated appliance in front.
15. The Redis password (Google Cloud) and access key (Azure) are in the Terraform state.
16. The service owns its database schema and can therefore change it; there is no separate migration account.

## NIST SP 800-53 Rev. 5

A map of who does what, not a statement that a control is met. Numbers refer to the gaps above.

| Family | Deployment configures | Application does | You still own |
| --- | --- | --- | --- |
| **AC** Access control | Default-deny network policy; private endpoints; no public database or cache; workload identities limited to what they use; no service account token in pods | Roles and scopes per action (AC-3, AC-6); ten failed sign-ins from one address lock that account for that address for 15 minutes (AC-7); tokens expire (AC-12) | Account lifecycle (AC-2: gaps 3, 4); banner (AC-8: gap 7); cloud and cluster roles; remote access |
| **AU** Audit | Kubernetes audit, control-plane, flow and database logs, encrypted with your key, kept for `log_retention_days` | Audit events for authentication and denied actions on standard output, text or JSON (`LOG_FORMAT`), including the client address; request ids (AU-2, AU-3: gap 6) | Shipping and retention of container logs (AU-4, AU-11: gap 9); review and alerting (AU-6); protection from administrators (AU-9); time source (AU-8) |
| **CM** Configuration | Everything as code; images by digest; locked provider versions; checksums for offline downloads; `restricted` pods; CIS profile on RKE2 | Refuses to start with unsafe or invalid settings; dependencies pinned by `Cargo.lock` | Change approval; host baseline and STIGs (CM-6); inventory (CM-8: gap 8) |
| **IA** Identification | Generated credentials, kept out of the Terraform plan and state except gap 15 | Passwords of 12 to 128 characters, stored as Argon2id; RS256 tokens; machine clients with their own keys | MFA and federation (IA-2: gap 2); authenticator lifecycle (IA-5); validated modules (IA-7: gap 1) |
| **SC** Communications | TLS 1.2 or later at the load balancer; customer-managed keys for secrets, database, cache and logs (SC-12, SC-28); segmentation (SC-7); FIPS endpoints and nodes as options | Limits on rate, request size, time and computation (SC-5); security headers | Validated cryptography (SC-13: gap 1); traffic inside the cluster (SC-8: gaps 10, 11); certificates (SC-17); DDoS protection and WAF; disk encryption on site |
| **SI** Integrity | Read-only root file system, no capabilities, seccomp; managed node updates in the clouds | Input validation; checks on ingested element sets; generic error messages | Scanning and patching (SI-2); malware protection (SI-3); monitoring (SI-4); authenticity of catalogue files (SI-7) |
| **CP** Contingency | Database backups and a standby in the clouds; replicas over zones | Stateless; drains requests on shutdown | Restore tests (CP-4); backups on site (CP-9); second region |
| **SR, RA, SA** Supply chain, risk | Pinned images and checksums | CI checks dependencies against advisories and licences | SBOM, signatures (gap 8); scans of images and Terraform; penetration test |

Policy, training, personnel, physical and incident-response families are entirely yours.

## Settings for these environments

1. Start from the government example of your cloud. Keep the endpoint and load balancer private, and FIPS nodes on.
2. On site, use RKE2 with a kernel in FIPS mode, encrypted disks, and external PostgreSQL and Redis with TLS.
3. Set `log_retention_days` to your records schedule, and install a log agent **before** go-live.
4. Pull images from your accredited registry, by digest, after scanning. Rebuild on an approved base image if you must
   ([how](DEPLOYMENT.md#air-gapped-sites)).
5. Keep `AUTH_ALLOW_SIGNUP=false` and a short `ACCESS_TOKEN_TTL_SECS`. `RUST_LOG` sets the tracing level. `LOG_FORMAT` is `text` or `json`.
6. Load the catalogue from reviewed files or an internal mirror instead of the internet.
7. Block `/docs` and, if unused, `/viewer` at the proxy.
8. Keep Terraform state in an encrypted bucket with restricted access and versioning.
