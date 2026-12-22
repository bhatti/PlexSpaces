// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Attribute readers, item codecs and definition reads.

use super::*;

impl DynamoDBWorkflowStorage {
    /// Helper: Read a stored JSON text attribute as a protobuf `Value`; an absent attribute
    /// is `None`
    pub(super) fn json_attr_to_value(
        item: &Item,
        key: &str,
    ) -> Result<Option<prost_types::Value>, WorkflowError> {
        let Some(attribute) = item.get(key) else {
            return Ok(None);
        };
        let text = attribute
            .as_s()
            .map_err(|_| WorkflowError::Serialization(format!("Invalid {}", key)))?;
        let value = serde_json::from_str::<Value>(text)
            .map_err(|e| WorkflowError::Serialization(format!("Invalid {}: {}", key, e)))?;
        json_value_to_prost_value(&value).map(Some)
    }

    /// Helper: the sort-key prefix shared by all signals named `signal_name`. The name is
    /// escaped so that a name containing the key delimiter cannot match another name's prefix.
    pub(super) fn signal_sk_prefix(signal_name: &str) -> String {
        let escaped = signal_name
            .replace('%', "%25")
            .replace(KEY_DELIMITER, "%23");
        format!("SIGNAL#{escaped}#")
    }

    /// Helper: the execution id embedded in a step execution id (`{execution_id}:{ulid}`)
    pub(super) fn execution_id_of_step(step_exec_id: &str) -> Option<&str> {
        step_exec_id
            .rsplit_once(STEP_ID_SEPARATOR)
            .map(|(execution_id, _)| execution_id)
            .filter(|execution_id| !execution_id.is_empty())
    }

    /// Helper: the string attribute `key` of an item, or "" (for log fields)
    pub(super) fn string_attr<'a>(item: &'a Item, key: &str) -> &'a str {
        item.get(key)
            .and_then(|v| v.as_s().ok())
            .map_or("", String::as_str)
    }

    /// Helper: the string attribute `key`, or "" if the item has none; an attribute of
    /// another type is an error rather than a silent default
    pub(super) fn optional_string_attr(item: &Item, key: &str) -> Result<String, WorkflowError> {
        match item.get(key) {
            None => Ok(String::new()),
            Some(value) => value
                .as_s()
                .cloned()
                .map_err(|_| WorkflowError::Serialization(format!("Invalid {}", key))),
        }
    }

    /// Helper: the number attribute `key`, or `None` if the item has none; an attribute of
    /// another type or one that does not parse is an error rather than a silent default
    pub(super) fn number_attr<T: std::str::FromStr>(
        item: &Item,
        key: &str,
    ) -> Result<Option<T>, WorkflowError> {
        let Some(value) = item.get(key) else {
            return Ok(None);
        };
        value
            .as_n()
            .ok()
            .and_then(|number| number.parse().ok())
            .map(Some)
            .ok_or_else(|| WorkflowError::Serialization(format!("Invalid {}", key)))
    }

    /// Helper: the labels map of an execution item; absent means no labels, and anything but
    /// a map of strings is an error
    pub(super) fn labels_attr(item: &Item) -> Result<HashMap<String, String>, WorkflowError> {
        let invalid = || WorkflowError::Serialization("Invalid labels".to_string());
        let Some(labels) = item.get("labels") else {
            return Ok(HashMap::new());
        };
        labels
            .as_m()
            .map_err(|_| invalid())?
            .iter()
            .map(|(key, value)| Ok((key.clone(), value.as_s().map_err(|_| invalid())?.clone())))
            .collect()
    }

    /// Reads the item at `(pk, sk)` of `table` with a strongly consistent read, so that a
    /// missing item really is missing and a write is visible to the next read.
    pub(super) async fn get_item(
        &self,
        table: String,
        pk: String,
        sk: &str,
    ) -> Result<Option<Item>, WorkflowError> {
        self.client
            .get_item()
            .table_name(&table)
            .consistent_read(true)
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S(sk.to_string()))
            .send()
            .await
            .map(|result| result.item().cloned())
            .map_err(|e| {
                error!(error = %e, table = %table, "DynamoDB get_item failed");
                super::super::transient::sdk_error("DynamoDB get_item failed", &e)
            })
    }

    /// Helper: up to `want` definition items of the caller's scope strictly after the
    /// `definition_order` value `after`, in the order of the eventually consistent scope index,
    /// optionally only those whose name starts with `name_prefix` (a `FilterExpression`, repeated
    /// by [`query_items`] until `want` matched, the scope ended or the round cap was hit).
    ///
    /// The index sort key `definition_order` is `{id}#{version}`, unique per version and
    /// immutable, so the order is (id, version) in byte order, the SQL order: a definition id
    /// holds no byte below `#` (`require_definition_part`), so the delimiter sorts below every
    /// byte of an id and there is no exception. The continuation is a RANGE condition
    /// on the sort key, not an `ExclusiveStartKey`, so a definition deleted between two pages
    /// cannot invalidate the cursor.
    pub(super) async fn definition_items(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        after: Option<String>,
        want: usize,
    ) -> Result<Read, WorkflowError> {
        let key_condition = match after {
            Some(_) => "tenant_namespace = :tn AND definition_order > :after",
            None => "tenant_namespace = :tn",
        };
        let mut spec = QuerySpec::new(self.definitions_table(), key_condition)
            .index(SCOPE_INDEX)
            .value(":tn", AttributeValue::S(Self::tenant_namespace_key(ctx)?));
        if let Some(after) = after {
            spec = spec.value(":after", AttributeValue::S(after));
        }
        // An empty prefix matches every name, as on SQL
        if let Some(prefix) = name_prefix.filter(|prefix| !prefix.is_empty()) {
            spec = spec
                .filter("begins_with(#name, :prefix)".to_string())
                .name("#name", "name")
                .value(":prefix", AttributeValue::S(prefix.to_string()));
        }
        query_items(self.client.clone(), spec, None, want).await
    }

    /// The `definition_order` value of version `version` of definition `id`.
    pub(super) fn definition_order(id: &str, version: &str) -> String {
        format!("{id}{KEY_DELIMITER}{version}")
    }

    /// Helper: the `definition_order` a definition listing continues after, from the token
    /// fields `[definition id, version]` (already scope-checked). A pair that could not be a
    /// stored definition is a malformed token.
    pub(super) fn definition_token_position(after: &[String]) -> Result<String, WorkflowError> {
        require_definition_part("id", &after[0]).map_err(|_| malformed_token())?;
        require_definition_part("version", &after[1]).map_err(|_| malformed_token())?;
        Ok(Self::definition_order(&after[0], &after[1]))
    }

    /// Helper: whether any execution of the caller's scope runs version `version` of
    /// definition `id`, from the eventually consistent `definition_index`: an execution created
    /// a moment ago may not be seen yet, so the answer is "no execution was indexed", not a
    /// guarantee.
    pub(super) async fn definition_is_referenced(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<bool, WorkflowError> {
        let reference = Self::definition_reference_key(ctx, id, version)?;
        let result = self
            .client
            .query()
            .table_name(self.executions_table())
            .index_name(DEFINITION_INDEX)
            .key_condition_expression("definition_ref = :reference")
            .expression_attribute_values(":reference", AttributeValue::S(reference))
            .limit(1)
            .send()
            .await
            .map_err(|e| {
                error!(error = %e, definition_id = %id, "Failed to query executions of a definition");
                super::super::transient::sdk_error("DynamoDB query failed", &e)
            })?;
        Ok(!result.items().is_empty())
    }

    /// Helper: every version of definition `id`, read [`MAX_PAGE_SIZE`] at a time. Used where
    /// all of one definition's versions are needed before any is touched (deleting every
    /// version refuses first if any is referenced); the number of versions of ONE definition is
    /// the bound.
    pub(super) async fn all_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
    ) -> Result<Vec<String>, WorkflowError> {
        let mut versions = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let read = self
                .definition_sort_keys(ctx, id, after.as_deref(), MAX_PAGE_SIZE)
                .await?;
            versions.extend(
                read.items
                    .iter()
                    .map(|item| Self::string_attr(item, "sk"))
                    .filter_map(|sort_key| sort_key.strip_prefix(DEFINITION_SORT_PREFIX))
                    .map(str::to_string),
            );
            // No filter here, so a read that is not the end is full and has a last item
            match (read.resume, read.items.last()) {
                (Some(_), Some(last)) => after = Some(Self::string_attr(last, "sk").to_string()),
                _ => return Ok(versions),
            }
        }
    }

    /// Helper: up to `want` sort-key items (`DEF#{version}`, in byte order) of the versions of
    /// definition `id` strictly after the sort key `after`, from a strongly consistent query on
    /// the definition's partition. The continuation is a range condition on the sort key (the
    /// partition holds only `DEF#` items), not an `ExclusiveStartKey`, so a version deleted
    /// between two pages cannot invalidate the cursor.
    pub(super) async fn definition_sort_keys(
        &self,
        ctx: &RequestContext,
        id: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Read, WorkflowError> {
        let pk = Self::definition_partition(ctx, id)?;
        let key_condition = match after {
            Some(_) => "pk = :pk AND sk > :after",
            None => "pk = :pk AND begins_with(sk, :prefix)",
        };
        let mut spec = QuerySpec::new(self.definitions_table(), key_condition)
            .consistent()
            .project("#sk")
            .name("#sk", "sk")
            .value(":pk", AttributeValue::S(pk));
        spec = match after {
            Some(sort_key) => spec.value(":after", AttributeValue::S(sort_key.to_string())),
            None => spec.value(
                ":prefix",
                AttributeValue::S(DEFINITION_SORT_PREFIX.to_string()),
            ),
        };
        query_items(self.client.clone(), spec, None, want).await
    }

    /// Helper: Convert DDB item to WorkflowDefinition
    pub(super) fn item_to_definition(item: &Item) -> Result<WorkflowDefinition, WorkflowError> {
        let encoded = item
            .get("definition_json")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing definition_json".to_string()))?;
        let bytes = BASE64
            .decode(encoded)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        WorkflowDefinition::decode(bytes.as_slice())
            .map_err(|e| WorkflowError::Serialization(e.to_string()))
    }

    /// Helper: Convert DDB item to WorkflowExecution
    pub(super) fn item_to_execution(item: &Item) -> Result<WorkflowExecution, WorkflowError> {
        let execution_id = item
            .get("execution_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing execution_id".to_string()))?
            .clone();

        let definition_id = item
            .get("definition_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing definition_id".to_string()))?
            .clone();

        let definition_version = item
            .get("definition_version")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing definition_version".to_string()))?
            .clone();

        let status_str = item
            .get("status")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing status".to_string()))?;
        let status = ExecutionStatus::from_sql_str(status_str)? as i32;

        let current_step_id = Self::optional_string_attr(item, "current_step_id")?;
        let input = Self::json_attr_to_value(item, "input_json")?;
        let output = Self::json_attr_to_value(item, "output_json")?;
        let error = Self::optional_string_attr(item, "error")?;
        let node_id = Self::optional_string_attr(item, "node_id")?;
        let labels = Self::labels_attr(item)?;
        let last_heartbeat = Self::number_attr::<i64>(item, "last_heartbeat")?
            .map(|seconds| prost_types::Timestamp { seconds, nanos: 0 });
        let not_before = Self::number_attr::<i64>(item, "not_before")?
            .map(|seconds| prost_types::Timestamp { seconds, nanos: 0 });
        let resume_attempts = Self::number_attr::<u32>(item, "resume_attempts")?.unwrap_or(0);

        Ok(WorkflowExecution {
            resume_attempts,
            not_before,
            execution_id,
            definition_id,
            definition_version,
            status,
            current_step_id,
            input,
            output,
            error,
            node_id,
            labels,
            last_heartbeat,
            ..Default::default()
        })
    }

    /// Helper: Convert DDB item to StepExecution
    pub(super) fn item_to_step_execution(item: &Item) -> Result<StepExecution, WorkflowError> {
        let step_execution_id = item
            .get("step_execution_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing step_execution_id".to_string()))?
            .clone();

        let execution_id = item
            .get("execution_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing execution_id".to_string()))?
            .clone();

        let step_id = item
            .get("step_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing step_id".to_string()))?
            .clone();

        let status_str = item
            .get("status")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| WorkflowError::Serialization("Missing status".to_string()))?;
        let status = StepStatus::from_sql_str(status_str)? as i32;

        let input = Self::json_attr_to_value(item, "input_json")?;
        let output = Self::json_attr_to_value(item, "output_json")?;

        let error = Self::optional_string_attr(item, "error")?;
        let attempt = Self::number_attr::<u32>(item, "attempt")?.unwrap_or(1);

        Ok(StepExecution {
            step_execution_id,
            execution_id,
            step_id,
            status,
            input,
            output,
            error,
            attempt,
            ..Default::default()
        })
    }

    /// Helper: the item of a new RUNNING step execution.
    pub(super) fn step_item(
        ctx: &RequestContext,
        execution_id: &str,
        step_execution_id: &str,
        step_id: &str,
        input_json: String,
        attempt: u32,
    ) -> Result<Item, WorkflowError> {
        Ok(HashMap::from([
            (
                "pk".to_string(),
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            ),
            (
                "sk".to_string(),
                AttributeValue::S(format!("STEP#{}", step_execution_id)),
            ),
            (
                "step_execution_id".to_string(),
                AttributeValue::S(step_execution_id.to_string()),
            ),
            (
                "execution_id".to_string(),
                AttributeValue::S(execution_id.to_string()),
            ),
            (
                "step_id".to_string(),
                AttributeValue::S(step_id.to_string()),
            ),
            (
                "status".to_string(),
                AttributeValue::S("RUNNING".to_string()),
            ),
            ("input_json".to_string(), AttributeValue::S(input_json)),
            (
                "attempt".to_string(),
                AttributeValue::N(attempt.to_string()),
            ),
            (
                "started_at".to_string(),
                AttributeValue::N(Utc::now().timestamp().to_string()),
            ),
        ]))
    }

    /// Helper: the update expression and values that complete a step execution with `status`
    /// and the optional `output` and `error`.
    pub(super) fn step_completion(
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(String, Item), WorkflowError> {
        let mut expression = "SET #status = :status, completed_at = :now".to_string();
        let mut values = HashMap::from([
            (
                ":status".to_string(),
                AttributeValue::S(status.as_sql_str().to_string()),
            ),
            (
                ":now".to_string(),
                AttributeValue::N(Utc::now().timestamp().to_string()),
            ),
        ]);
        if let Some(output) = output {
            check_json_value(&output)?;
            let output_json = serde_json::to_string(&output)
                .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
            expression.push_str(", output_json = :output");
            values.insert(":output".to_string(), AttributeValue::S(output_json));
        }
        if let Some(error) = error {
            // `error` is a DynamoDB reserved word: the caller binds `#error` (only when a text
            // is given, DynamoDB rejects a name no expression uses)
            expression.push_str(", #error = :error");
            values.insert(":error".to_string(), AttributeValue::S(error));
        }
        Ok((expression, values))
    }

    /// Helper: up to `want` step items of an execution strictly after the step execution id
    /// `after`, in sort-key order (`STEP#{step execution id}`), from a strongly consistent query
    /// on its partition (which holds only `STEP#` items). The continuation is a range condition
    /// on the sort key, not an `ExclusiveStartKey`.
    pub(super) async fn step_items(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Read, WorkflowError> {
        let pk = Self::composite_key(ctx, execution_id)?;
        let key_condition = match after {
            Some(_) => "pk = :pk AND sk > :after",
            None => "pk = :pk AND begins_with(sk, :sk_prefix)",
        };
        let mut spec = QuerySpec::new(self.step_executions_table(), key_condition)
            .consistent()
            .value(":pk", AttributeValue::S(pk));
        spec = match after {
            Some(step_execution_id) => spec.value(
                ":after",
                AttributeValue::S(format!("{STEP_SORT_PREFIX}{step_execution_id}")),
            ),
            None => spec.value(
                ":sk_prefix",
                AttributeValue::S(STEP_SORT_PREFIX.to_string()),
            ),
        };
        query_items(self.client.clone(), spec, None, want).await
    }
}
