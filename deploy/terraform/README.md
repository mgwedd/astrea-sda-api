# Terraform

Each directory under `envs/` is a root you run. It creates the platform (`modules/<cloud>`) and
installs the Helm chart on it (`modules/app`).

| Root | Creates |
| --- | --- |
| `envs/aws` | VPC, EKS Auto Mode, RDS PostgreSQL, ElastiCache, ECR, KMS, Secrets Manager, ALB |
| `envs/gcp` | VPC, GKE Autopilot, Cloud SQL, Memorystore, Artifact Registry, Cloud KMS, Secret Manager, Application Load Balancer |
| `envs/azure` | VNet, AKS, PostgreSQL Flexible Server, Managed Redis, ACR, Key Vault, Gateway API load balancer |
| `envs/existing-cluster` | Only the release, on a cluster you have |

All three clouds: customer-managed keys for Kubernetes Secrets, database, cache and logs; private nodes;
no public address on database or cache; TLS 1.2 or later from client to load balancer; network flow and
control-plane audit logs with `log_retention_days`.

These roots have been validated statically. They have not been applied to a real account: do a first
run in a test account and read the plan.

## Run

Needs Terraform 1.12 or later, the cloud's CLI signed in, and for Azure `kubelogin`.

```sh
cd deploy/terraform/envs/aws                      # or gcp, azure
cp terraform.tfvars.example terraform.tfvars      # edit
cp backend.tf.example backend.tf                  # edit; the state belongs in an encrypted bucket
terraform init

# 1. The platform, without the release: the registry has to exist before the image can be pushed.
terraform apply -target=module.platform

# 2. Build for the nodes' architecture and push. Use the printed image_repository_url.
docker build --platform linux/amd64 -t REGISTRY/astrea-sda-api:0.1.0 ../../../..
docker push REGISTRY/astrea-sda-api:0.1.0         # prints the digest: set image_digest

# 3. The release.
terraform apply
```

With `image_registry` and `image_repository` pointing at a registry you already have, step 1 and 2 are
not needed. Then point DNS for `hostname` at the load balancer (see the outputs).

`envs/existing-cluster` takes one `terraform apply`, after you created the namespace and Secret as the
[chart README](../helm/astrea-sda-api/README.md) shows.

## Private cluster endpoint

`cluster_endpoint_cidrs` (Azure: `operator_cidrs`) lists the addresses that may reach the Kubernetes
API. Left empty, the API has a private address only, and Terraform must run inside the network: a build
agent, bastion or VPN. Create that access first; these modules do not.

## Credentials

Terraform generates the database password, the first admin's password and the JWT signing key as
ephemeral values, writes them to the cloud's secret store and copies them into the Kubernetes Secret.
They are in neither plan nor state. Exceptions: the Redis password on Google Cloud and the Redis access
key on Azure are read by the provider and **are in the state**. Treat the state as a secret.

- First admin: read the password from the secret in `credentials_secret_*` and sign in. Then set
  `bootstrap_admin_email = null`, or every start resets that account. The account itself stays.
- Rotate: raise `secrets_revision` by one and apply. All credentials change together, and every token
  issued so far stops working.

## Government and sovereign regions

Same roots, other variables.

| Target | Start from | What differs |
| --- | --- | --- |
| AWS GovCloud (US) | `envs/aws/govcloud.tfvars.example` | FIPS API endpoints, FIPS node image, `aws-us-gov` ARNs (derived, not typed in) |
| Azure Government | `envs/azure/azure-government.tfvars.example` | `environment = "usgovernment"`, FIPS nodes, Redis in the cluster |
| Google Cloud Assured Workloads | `envs/gcp/assured-workloads.tfvars.example` | You create the Assured Workloads folder and a project in it first; its policies restrict regions and services |
| Other sovereign regions | the cloud's normal example | Check that each service above exists there |

`docs/COMPLIANCE.md` maps this to control families. Nothing here is authorized or assessed.

## Known limits

**All**
- Values you pass in `helm_values` override the platform's. Lists are replaced, not merged; that
  includes `extraObjects`.
- The service connects to PostgreSQL as the owner of its database, because it runs its own migrations.
- `terraform destroy` stops at deletion protection. To lift it, set `deletion_protection = false` on
  `module.platform` in the root's `main.tf` and apply first.

**AWS**
- Container output is not shipped anywhere. Install a log agent: audit events are written there.
- With `fips_nodes`, EKS's own add-on pods may still run on the built-in, non-FIPS node pools.
- Traffic to AWS APIs leaves through the NAT gateway; there are no interface endpoints.

**Google Cloud**
- Key rings cannot be deleted. A second installation in the same project needs another `name`.
- The `_Default` log bucket keeps its own 30-day copy under Google's keys.
- The connection to Memorystore is encrypted, but the service does not verify the server's certificate.

**Azure**
- Container output is not shipped anywhere, as on AWS.
- Create the TLS certificate Secret (`tls_secret_name`) yourself. Until then the load balancer refuses
  connections.
- The Gateway API and the Key Vault encryption of Secrets are set through `azapi`, because `azurerm`
  has no arguments for them. Check after upgrading `azurerm` that an unrelated change to the cluster
  leaves both settings alone.
- The management lock also refuses the deletion of a node pool, which Terraform does when the VM size or
  another fixed property changes. Lift it for that work, as described above.
- Virtual network flow logs stop when the log storage's key changes, so that key is not rotated
  automatically. To rotate it, turn the flow log off and on again.
- `EncryptionAtHost` has to be registered in the subscription before `host_encryption = true`.
- **Azure Government:** the Gateway API add-on is not confirmed there. If the first apply rejects it,
  install an ingress controller and use the chart's `ingress` values. Redis runs as a pod and is
  reached over plain TCP inside the cluster. Key Vault accepts connections from any network, because
  the Kubernetes integration available there needs it; role assignments still apply. Stay below
  Kubernetes 1.37.
