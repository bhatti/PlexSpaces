#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# Kubernetes deployment automation script
#
# Usage (works from any directory):
#   ./scripts/deploy-k8s.sh [namespace] [deployment|statefulset]
#
# Examples:
#   ./scripts/deploy-k8s.sh
#   ./scripts/deploy-k8s.sh plexspaces statefulset
#
# The manifests run the image `plexspaces:latest`. To run another tag, change the image of the
# applied workload afterwards:
#   kubectl set image deployment/plexspaces-node plexspaces=plexspaces:v0.1.0 -n <namespace>
#   kubectl set image statefulset/plexspaces-node plexspaces=plexspaces:v0.1.0 -n <namespace>
# (the container name is `plexspaces`; check it in k8s/<workload>.yaml).
#
# Secrets (this script never applies k8s/secrets.yaml: its empty values would reset a Secret
# you already filled in). It checks that they exist and stops with the command to create them:
#
#   plexspaces-jwt (both workloads): the ES256 key shared by every node. Created here from
#   certs/jwt-es256.pem when that file exists and the Secret does not; otherwise create it:
#     openssl ecparam -genkey -name prime256v1 -noout -out jwt-es256.pem
#     kubectl create secret generic plexspaces-jwt --from-file=jwt-es256.pem=jwt-es256.pem
#
#   plexspaces-db-credentials (statefulset only: the shared Postgres database):
#     kubectl create secret generic plexspaces-db-credentials \
#       --from-literal=postgres-host=... --from-literal=postgres-port=5432 \
#       --from-literal=postgres-database=... --from-literal=postgres-user=... \
#       --from-literal=postgres-password=...
#
# The nodes do not terminate TLS; for transport security put a service mesh or TLS sidecar in
# front of them (see k8s/statefulset.yaml).

set -euo pipefail

# Paths below (k8s/, certs/) are relative to the repository root.
cd "$(dirname "$0")/.."

NAMESPACE="${1:-default}"
WORKLOAD="${2:-deployment}"
JWT_KEY_FILE="certs/jwt-es256.pem"

case "${WORKLOAD}" in
  deployment|statefulset) ;;
  *) echo "workload must be 'deployment' or 'statefulset', got '${WORKLOAD}'" >&2; exit 2 ;;
esac

echo "🚀 Deploying PlexSpaces to Kubernetes"
echo "   Namespace: ${NAMESPACE}"
echo "   Workload: ${WORKLOAD}"

# Create namespace if it doesn't exist
kubectl create namespace "${NAMESPACE}" --dry-run=client -o yaml | kubectl apply -f -

secret_exists() {
  kubectl get secret "$1" -n "${NAMESPACE}" >/dev/null 2>&1
}

echo "🔐 Checking Secrets..."
if ! secret_exists plexspaces-jwt; then
  if [ -f "${JWT_KEY_FILE}" ]; then
    kubectl create secret generic plexspaces-jwt \
      --from-file=jwt-es256.pem="${JWT_KEY_FILE}" -n "${NAMESPACE}"
  else
    echo "Secret plexspaces-jwt is missing and ${JWT_KEY_FILE} does not exist." >&2
    echo "Create the key and the Secret (see the header of this script)." >&2
    exit 1
  fi
fi
if [ "${WORKLOAD}" = "statefulset" ] && ! secret_exists plexspaces-db-credentials; then
  echo "Secret plexspaces-db-credentials is missing (see the header of this script)." >&2
  exit 1
fi

# Apply the chosen manifest once (it holds the ConfigMap, Services and the workload).
echo "📦 Applying ${WORKLOAD}..."
kubectl apply -f "k8s/${WORKLOAD}.yaml" -n "${NAMESPACE}"

echo "⏳ Waiting for ${WORKLOAD} to be ready..."
if [ "${WORKLOAD}" = "deployment" ]; then
  kubectl wait --for=condition=available --timeout=300s deployment/plexspaces-node -n "${NAMESPACE}"
else
  kubectl rollout status statefulset/plexspaces-node --timeout=300s -n "${NAMESPACE}"
fi

# Show status
echo "✅ Deployment complete!"
kubectl get pods -n "${NAMESPACE}" -l app=plexspaces
kubectl get svc -n "${NAMESPACE}" -l app=plexspaces

echo ""
echo "📊 To check logs:"
echo "   kubectl logs -f -l app=plexspaces -n ${NAMESPACE}"
echo ""
echo "🔍 To check health:"
echo "   kubectl get pods -n ${NAMESPACE} -l app=plexspaces"
echo ""
echo "🗑️  To delete:"
echo "   kubectl delete -f k8s/${WORKLOAD}.yaml -n ${NAMESPACE}"
