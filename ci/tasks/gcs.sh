#!/bin/bash
#   gcs.sh upload <local-dir> <prefix>        upload <local-dir>/*.tar.gz to <prefix>/
#   gcs.sh fetch-latest <prefix> <local-dir>  download the newest <prefix>/*.tar.gz
# Authenticates as GCP_SERVICE_ACCOUNT via Workload Identity Federation
# (bindings: galoy-deployments gcp/galoy-agents/platform/bucket.tf).

set -euo pipefail

: "${GCS_BUCKET:?}" "${GCP_SERVICE_ACCOUNT:?}" "${GCP_OIDC_TOKEN:?}"

creds_dir="$(mktemp -d)"
trap 'rm -rf "${creds_dir}"' EXIT
(
  umask 077
  printenv GCP_OIDC_TOKEN > "${creds_dir}/oidc-token"
  printf '{"type":"external_account","audience":"%s","subject_token_type":"urn:ietf:params:oauth:token-type:jwt","token_url":"https://sts.googleapis.com/v1/token","service_account_impersonation_url":"%s","credential_source":{"file":"%s"}}\n' \
    "//iam.googleapis.com/projects/86918062699/locations/global/workloadIdentityPools/concourse/providers/concourse-oidc" \
    "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/${GCP_SERVICE_ACCOUNT}:generateAccessToken" \
    "${creds_dir}/oidc-token" > "${creds_dir}/credentials.json"
)
gcloud auth login --cred-file="${creds_dir}/credentials.json" --quiet

case "${1:-}" in
  upload)
    gcloud storage cp --no-clobber "$2"/*.tar.gz "gs://${GCS_BUCKET}/$3/"
    ;;
  fetch-latest)
    latest="$(gcloud storage objects list "gs://${GCS_BUCKET}/$2/*.tar.gz" \
      --sort-by=~creation_time --limit=1 --format='value(name)')"
    if [[ -z "${latest}" ]]; then
      echo "No objects under gs://${GCS_BUCKET}/$2/" >&2
      exit 1
    fi
    echo "Fetching gs://${GCS_BUCKET}/${latest}"
    gcloud storage cp "gs://${GCS_BUCKET}/${latest}" "$3/"
    ;;
  *)
    echo "usage: $0 upload <local-dir> <prefix> | fetch-latest <prefix> <local-dir>" >&2
    exit 2
    ;;
esac
