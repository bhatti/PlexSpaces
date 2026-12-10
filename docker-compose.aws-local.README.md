# AWS Local Testing Setup

This docker-compose file provides local instances of AWS services for development and testing.

## Services

### DynamoDB Local
- **Port**: 8000
- **Purpose**: Local DynamoDB emulator for testing
- **Used by**: locks, scheduler, keyvalue, workflow, journaling, tuplespace, blob metadata
- **Endpoint**: `http://localhost:8000`

### LocalStack
- **Port**: 4566 (edge port)
- **Purpose**: AWS service emulator (SQS, S3, etc.)
- **Used by**: channel (SQS), blob storage (S3)
- **Endpoint**: `http://localhost:4566`

## Usage

### Start Services
```bash
docker-compose -f docker-compose.aws-local.yml up -d
```

### Stop Services
```bash
docker-compose -f docker-compose.aws-local.yml down
```

### View Logs
```bash
docker-compose -f docker-compose.aws-local.yml logs -f
```

## Environment Variables

Set these environment variables to use local AWS services:

```bash
# AWS Region (required)
export AWS_REGION=us-east-1

# DynamoDB Local endpoint
export DYNAMODB_ENDPOINT_URL=http://localhost:8000

# LocalStack endpoints (SQS, S3)
export SQS_ENDPOINT_URL=http://localhost:4566
export S3_ENDPOINT_URL=http://localhost:4566

# AWS credentials (for LocalStack, use dummy values)
export AWS_ACCESS_KEY_ID=test
export AWS_SECRET_ACCESS_KEY=test
```

## Testing

### Test DynamoDB Local
```bash
# List tables
aws dynamodb list-tables --endpoint-url http://localhost:8000 --region us-east-1

# Create a test table
aws dynamodb create-table \
  --table-name test-table \
  --attribute-definitions AttributeName=id,AttributeType=S \
  --key-schema AttributeName=id,KeyType=HASH \
  --billing-mode PAY_PER_REQUEST \
  --endpoint-url http://localhost:8000 \
  --region us-east-1
```

### Test LocalStack SQS
```bash
# Create a queue
aws sqs create-queue \
  --queue-name test-queue \
  --endpoint-url http://localhost:4566 \
  --region us-east-1

# List queues
aws sqs list-queues \
  --endpoint-url http://localhost:4566 \
  --region us-east-1
```

### Test LocalStack S3
```bash
# Create a bucket
aws s3 mb s3://test-bucket \
  --endpoint-url http://localhost:4566 \
  --region us-east-1

# List buckets
aws s3 ls \
  --endpoint-url http://localhost:4566
```

## Running Tests

The DynamoDB integration tests are `#[ignore]`d and are run with `--ignored`. The shared test
helpers (`plexspaces_test_utils::service_guards`) read the endpoint from `DYNAMODB_ENDPOINT_URL`
(default `http://localhost:8000`) and default the region and the dummy credentials.

### Workflow storage (DynamoDB)

```bash
# 1. Start DynamoDB Local (in-memory) on port 8000, with or without LocalStack
docker-compose -f docker-compose.aws-local.yml up -d dynamodb-local

# 2. Point the tests at it
export DYNAMODB_ENDPOINT_URL=http://localhost:8000
export AWS_REGION=us-east-1
export AWS_ACCESS_KEY_ID=test
export AWS_SECRET_ACCESS_KEY=test

# 3. Run the ignored workflow tests
cargo test -p plexspaces-workflow --features ddb-backend --test integration_tests -- --ignored
```

`make test-aws-local` runs the same command (with these variables defaulted to the values
above), so it only needs DynamoDB Local running (`make docker-compose-aws-local-up`).

The tables are created on first use under the prefix `plexspaces-workflow-test`. A table
created by an earlier version of the workflow storage lacks the indexes the current version
queries or has them with other keys or projection (for example the old `recovery_index`), and
the test setup then fails naming the index: restart the container (the data is in memory), or
delete the `plexspaces-workflow-test-*` tables.

The stale-execution tests set up staleness by writing old heartbeats through the raw client;
none of the tests waits for the clock.

### Other backends

The key-value, lock and tuple space DynamoDB tests read their own variables and use their own
test names; see the README of each crate (for example
[`crates/keyvalue/README.md`](crates/keyvalue/README.md)) for the exact commands. The `test-aws-local`
Makefile target runs `scripts/test-aws-integration.sh`, which is not in the repository, so run
the commands of the crate you are testing directly.

## Data Persistence

- **DynamoDB Local**: Uses `-inMemory` flag (data lost on restart)
- **LocalStack**: Data persisted in `./localstack-data` volume

## Troubleshooting

### Port Already in Use
If ports 8000 or 4566 are already in use, modify the port mappings in `docker-compose.aws-local.yml`.

### Services Not Starting
Check logs:
```bash
docker-compose -f docker-compose.aws-local.yml logs
```

### Connection Refused
Ensure services are healthy:
```bash
docker-compose -f docker-compose.aws-local.yml ps
```

Wait for services to be healthy before running tests.

