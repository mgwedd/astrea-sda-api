# Deployment files

[docs/DEPLOYMENT.md](../docs/DEPLOYMENT.md) helps you choose and covers operation;
[docs/COMPLIANCE.md](../docs/COMPLIANCE.md) covers FedRAMP and DoD targets.

| Directory | Contents |
| --- | --- |
| [helm/astrea-sda-api](helm/astrea-sda-api/README.md) | The chart every Kubernetes install uses |
| [terraform](terraform/README.md) | AWS and GovCloud, Google Cloud, Azure and Azure Government, existing clusters |
| [k3s](k3s/README.md) | RKE2 or k3s on your own Linux machines, with an offline bundle |
| [compose](compose/README.md) | One host with Docker, on macOS, Windows or Linux |
| [systemd](systemd/README.md) | The bare binary on a Linux host |

The service's environment variables are set in one file per flavour: `helm/astrea-sda-api/values.yaml`,
`compose/.env.example` and `systemd/astrea.env.example`. Variables that follow from the layout are the
exception: `helm/astrea-sda-api/templates/_env.tpl`, `compose/compose.yaml`, `systemd/astrea-sda-api.service`,
and the proxy count in `terraform/modules/*`.
