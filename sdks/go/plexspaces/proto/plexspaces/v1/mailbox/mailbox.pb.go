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

// PlexSpaces Mailbox API
//
// ## Purpose
// Manages message queuing and delivery for actors with configurable semantics.
// Mailboxes provide the messaging substrate that enables asynchronous actor
// communication with backpressure, priority, and deduplication support.
//
// ## Architecture Context
// This proto file supports **Pillar 2 (Erlang/OTP Philosophy)** of PlexSpaces.
// It provides the messaging foundation that enables:
// - Asynchronous message delivery (fire-and-forget)
// - Priority-based message processing (system > high > normal > low)
// - Bounded queues with backpressure (prevent memory exhaustion)
// - Message deduplication (at-most-once semantics)
// - Message expiration (TTL to prevent stale messages)
//
// ### Integration with Other Pillars
// - **Pillar 1 (TupleSpace)**: Alternative to direct messaging for decoupled communication
// - **Pillar 3 (Durability)**: Mailbox operations journaled for replay after failures
// - **Pillar 4 (WASM)**: WASM actors have mailboxes just like native actors
// - **Pillar 5 (Firecracker)**: Mailboxes can span VM boundaries for isolation
//
// ## Component Interactions
// - **Used by**: All actors for receiving messages
// - **Depends on**: common.proto (actor IDs, metadata, QoS levels)
// - **Provides**: Message queue abstraction for actor communication
//
// ## Design Decisions
// - **Why four mailbox types**:
//   - FIFO: Predictable ordering (most common, default)
//   - PRIORITY: Urgent messages first (system messages, control plane)
//   - BOUNDED: Memory safety (prevents OOM from message floods)
//   - UNBOUNDED: Simplest (development, low-traffic scenarios)
//
// - **Why six priority levels**:
//   - SYSTEM (10): Lifecycle, supervision (always processed first)
//   - HIGHEST (5): Critical business operations
//   - HIGH (4): Important but not critical
//   - NORMAL (3): Default priority (most messages)
//   - LOW (2): Background tasks, cleanup
//   - LOWEST (1): Bulk operations, analytics
//
// - **Why three backpressure strategies** (consolidated in common.proto):
//   - ERROR: Explicit failure (caller handles overflow; default)
//   - DROP_OLDEST: Time-sensitive data (latest is most valuable)
//   - DROP_NEWEST: Queue-like semantics (preserve order)
//
// - **Why message deduplication**:
//   - Network retries can create duplicates
//   - At-most-once semantics without complex protocols
//   - Configurable window (balance memory vs accuracy)
//
// - **Why message TTL**:
//   - Prevents processing stale messages (e.g., 5-minute-old price quote)
//   - Automatic cleanup of unprocessed messages
//   - Bounded memory growth
//
// ## Mailbox Type Comparison
//
// ### FIFO (Default)
// ```
// Enqueue: [A, B, C, D]
// Dequeue: A → B → C → D (strict order)
//
// Use when: Order matters (e.g., event processing, state machines)
// ```
//
// ### PRIORITY
// ```
// Enqueue: [normal:A, high:B, system:C, low:D]
// Dequeue: C → B → A → D (priority order)
//
// Use when: Some messages more urgent (e.g., health checks, shutdown signals)
// ```
//
// ### BOUNDED (capacity=3)
// ```
// Current: [A, B, C] (full)
// Enqueue D: Apply backpressure strategy
//   - ERROR: Return error to sender (default)
//   - DROP_OLDEST: Remove A, add D → [B, C, D]
//   - DROP_NEWEST: Reject D → [A, B, C]
//
// Use when: Memory safety critical (prevent OOM)
// ```
//
// ### UNBOUNDED
// ```
// Enqueue: [A, B, C, D, ... unlimited]
//
// Use when: Development, low traffic, controlled environments
// WARNING: Can cause OOM in production
// ```
//
// ## Backpressure Strategy Comparison
//
// ### ERROR (Default for bounded)
// - Returns error immediately to the sender
// - Pro: Explicit failure handling, no deadlock risk
// - Con: Caller must handle retry logic
// - Use: When sender needs to know about overflow and decide how to proceed
//
// ### DROP_OLDEST
// - Remove oldest message, add new one
// - Pro: Always accepts new messages
// - Con: Can lose important old messages
// - Use: Real-time data (sensor readings, prices)
//
// ### DROP_NEWEST
// - Reject new message, keep queue unchanged
// - Pro: Preserves FIFO order
// - Con: New messages rejected
// - Use: Sequential processing where order critical

// Code generated by protoc-gen-go. DO NOT EDIT.
// versions:
// 	protoc-gen-go v1.36.11
// 	protoc        (unknown)
// source: plexspaces/v1/mailbox/mailbox.proto

package mailboxv1

import (
	_ "buf.build/gen/go/bufbuild/protovalidate/protocolbuffers/go/buf/validate"
	v1 "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1"
	channel "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/channel"
	common "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/common"
	_ "github.com/grpc-ecosystem/grpc-gateway/v2/protoc-gen-openapiv2/options"
	_ "google.golang.org/genproto/googleapis/api/annotations"
	protoreflect "google.golang.org/protobuf/reflect/protoreflect"
	protoimpl "google.golang.org/protobuf/runtime/protoimpl"
	durationpb "google.golang.org/protobuf/types/known/durationpb"
	timestamppb "google.golang.org/protobuf/types/known/timestamppb"
	reflect "reflect"
	sync "sync"
	unsafe "unsafe"
)

const (
	// Verify that this generated code is sufficiently up-to-date.
	_ = protoimpl.EnforceVersion(20 - protoimpl.MinVersion)
	// Verify that runtime/protoimpl is sufficiently up-to-date.
	_ = protoimpl.EnforceVersion(protoimpl.MaxVersion - 20)
)

// Mailbox type
type MailboxType int32

const (
	MailboxType_MAILBOX_TYPE_UNSPECIFIED MailboxType = 0
	// First-In-First-Out queue
	MailboxType_FIFO MailboxType = 1
	// Priority-based queue
	MailboxType_PRIORITY MailboxType = 2
	// Bounded queue with backpressure
	MailboxType_BOUNDED MailboxType = 3
	// Unbounded queue (default)
	MailboxType_UNBOUNDED MailboxType = 4
)

// Enum value maps for MailboxType.
var (
	MailboxType_name = map[int32]string{
		0: "MAILBOX_TYPE_UNSPECIFIED",
		1: "FIFO",
		2: "PRIORITY",
		3: "BOUNDED",
		4: "UNBOUNDED",
	}
	MailboxType_value = map[string]int32{
		"MAILBOX_TYPE_UNSPECIFIED": 0,
		"FIFO":                     1,
		"PRIORITY":                 2,
		"BOUNDED":                  3,
		"UNBOUNDED":                4,
	}
)

func (x MailboxType) Enum() *MailboxType {
	p := new(MailboxType)
	*p = x
	return p
}

func (x MailboxType) String() string {
	return protoimpl.X.EnumStringOf(x.Descriptor(), protoreflect.EnumNumber(x))
}

func (MailboxType) Descriptor() protoreflect.EnumDescriptor {
	return file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[0].Descriptor()
}

func (MailboxType) Type() protoreflect.EnumType {
	return &file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[0]
}

func (x MailboxType) Number() protoreflect.EnumNumber {
	return protoreflect.EnumNumber(x)
}

// Deprecated: Use MailboxType.Descriptor instead.
func (MailboxType) EnumDescriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{0}
}

// Message priority
type MessagePriority int32

const (
	MessagePriority_MESSAGE_PRIORITY_UNSPECIFIED MessagePriority = 0
	MessagePriority_LOWEST                       MessagePriority = 1
	MessagePriority_LOW                          MessagePriority = 2
	MessagePriority_NORMAL                       MessagePriority = 3
	MessagePriority_HIGH                         MessagePriority = 4
	MessagePriority_HIGHEST                      MessagePriority = 5
	MessagePriority_SYSTEM                       MessagePriority = 10 // System messages always processed first
)

// Enum value maps for MessagePriority.
var (
	MessagePriority_name = map[int32]string{
		0:  "MESSAGE_PRIORITY_UNSPECIFIED",
		1:  "LOWEST",
		2:  "LOW",
		3:  "NORMAL",
		4:  "HIGH",
		5:  "HIGHEST",
		10: "SYSTEM",
	}
	MessagePriority_value = map[string]int32{
		"MESSAGE_PRIORITY_UNSPECIFIED": 0,
		"LOWEST":                       1,
		"LOW":                          2,
		"NORMAL":                       3,
		"HIGH":                         4,
		"HIGHEST":                      5,
		"SYSTEM":                       10,
	}
)

func (x MessagePriority) Enum() *MessagePriority {
	p := new(MessagePriority)
	*p = x
	return p
}

func (x MessagePriority) String() string {
	return protoimpl.X.EnumStringOf(x.Descriptor(), protoreflect.EnumNumber(x))
}

func (MessagePriority) Descriptor() protoreflect.EnumDescriptor {
	return file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[1].Descriptor()
}

func (MessagePriority) Type() protoreflect.EnumType {
	return &file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[1]
}

func (x MessagePriority) Number() protoreflect.EnumNumber {
	return protoreflect.EnumNumber(x)
}

// Deprecated: Use MessagePriority.Descriptor instead.
func (MessagePriority) EnumDescriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{1}
}

// Ordering strategy for mailbox messages
//
// ## Purpose
// Defines how messages are ordered when dequeued.
// Composable strategy pattern for flexible mailbox implementations.
type OrderingStrategy int32

const (
	OrderingStrategy_ORDERING_STRATEGY_UNSPECIFIED OrderingStrategy = 0
	// First-in-first-out (default, preserves order)
	OrderingStrategy_ORDERING_FIFO OrderingStrategy = 1
	// Priority-based (high priority first)
	OrderingStrategy_ORDERING_PRIORITY OrderingStrategy = 2
	// LIFO (last-in-first-out, stack-like)
	OrderingStrategy_ORDERING_LIFO OrderingStrategy = 3
	// Random (for load balancing)
	OrderingStrategy_ORDERING_RANDOM OrderingStrategy = 4
)

// Enum value maps for OrderingStrategy.
var (
	OrderingStrategy_name = map[int32]string{
		0: "ORDERING_STRATEGY_UNSPECIFIED",
		1: "ORDERING_FIFO",
		2: "ORDERING_PRIORITY",
		3: "ORDERING_LIFO",
		4: "ORDERING_RANDOM",
	}
	OrderingStrategy_value = map[string]int32{
		"ORDERING_STRATEGY_UNSPECIFIED": 0,
		"ORDERING_FIFO":                 1,
		"ORDERING_PRIORITY":             2,
		"ORDERING_LIFO":                 3,
		"ORDERING_RANDOM":               4,
	}
)

func (x OrderingStrategy) Enum() *OrderingStrategy {
	p := new(OrderingStrategy)
	*p = x
	return p
}

func (x OrderingStrategy) String() string {
	return protoimpl.X.EnumStringOf(x.Descriptor(), protoreflect.EnumNumber(x))
}

func (OrderingStrategy) Descriptor() protoreflect.EnumDescriptor {
	return file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[2].Descriptor()
}

func (OrderingStrategy) Type() protoreflect.EnumType {
	return &file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[2]
}

func (x OrderingStrategy) Number() protoreflect.EnumNumber {
	return protoreflect.EnumNumber(x)
}

// Deprecated: Use OrderingStrategy.Descriptor instead.
func (OrderingStrategy) EnumDescriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{2}
}

// Mailbox error types
//
// ## Purpose
// Defines error types for mailbox operations.
// Used in error responses and for error handling in mailbox service.
// Mailbox error types
//
// ## Client handling
//   - MAILBOX_ERROR_FULL: transient; retry after `retry-after-ms` gRPC trailer (default 100 ms).
//     Maps to gRPC RESOURCE_EXHAUSTED (code 8) which is in the default retry list.
//   - All other errors: non-retryable unless otherwise noted.
type MailboxError int32

const (
	MailboxError_MAILBOX_ERROR_UNSPECIFIED MailboxError = 0
	// Mailbox not found
	MailboxError_MAILBOX_ERROR_NOT_FOUND MailboxError = 1
	// Mailbox is full (in-memory channel at capacity).
	// Transient — retry after the `retry-after-ms` value in gRPC trailing metadata.
	// Maps to gRPC RESOURCE_EXHAUSTED (code 8).
	MailboxError_MAILBOX_ERROR_FULL MailboxError = 2
	// Message timeout (message expired before delivery)
	MailboxError_MAILBOX_ERROR_TIMEOUT MailboxError = 3
	// Invalid configuration
	MailboxError_MAILBOX_ERROR_INVALID_CONFIG MailboxError = 4
	// Storage operation failed
	MailboxError_MAILBOX_ERROR_STORAGE MailboxError = 5
	// Serialization/deserialization failed
	MailboxError_MAILBOX_ERROR_SERIALIZATION MailboxError = 6
	// Durable delivery was requested (a persistent channel provider or an injected channel) but
	// the backend cannot provide it: it is in-memory, best-effort, or lacks explicit ack and
	// redelivery. A configuration error returned at mailbox creation, never downgraded silently.
	MailboxError_MAILBOX_ERROR_PERSISTENCE_UNAVAILABLE MailboxError = 7
	// The mailbox no longer accepts data messages because its actor is draining for a graceful
	// stop. The refused message is handed back to the sender, which delivers it again to the
	// actor's next incarnation; control messages are never refused.
	MailboxError_MAILBOX_ERROR_CLOSED MailboxError = 8
)

// Enum value maps for MailboxError.
var (
	MailboxError_name = map[int32]string{
		0: "MAILBOX_ERROR_UNSPECIFIED",
		1: "MAILBOX_ERROR_NOT_FOUND",
		2: "MAILBOX_ERROR_FULL",
		3: "MAILBOX_ERROR_TIMEOUT",
		4: "MAILBOX_ERROR_INVALID_CONFIG",
		5: "MAILBOX_ERROR_STORAGE",
		6: "MAILBOX_ERROR_SERIALIZATION",
		7: "MAILBOX_ERROR_PERSISTENCE_UNAVAILABLE",
		8: "MAILBOX_ERROR_CLOSED",
	}
	MailboxError_value = map[string]int32{
		"MAILBOX_ERROR_UNSPECIFIED":             0,
		"MAILBOX_ERROR_NOT_FOUND":               1,
		"MAILBOX_ERROR_FULL":                    2,
		"MAILBOX_ERROR_TIMEOUT":                 3,
		"MAILBOX_ERROR_INVALID_CONFIG":          4,
		"MAILBOX_ERROR_STORAGE":                 5,
		"MAILBOX_ERROR_SERIALIZATION":           6,
		"MAILBOX_ERROR_PERSISTENCE_UNAVAILABLE": 7,
		"MAILBOX_ERROR_CLOSED":                  8,
	}
)

func (x MailboxError) Enum() *MailboxError {
	p := new(MailboxError)
	*p = x
	return p
}

func (x MailboxError) String() string {
	return protoimpl.X.EnumStringOf(x.Descriptor(), protoreflect.EnumNumber(x))
}

func (MailboxError) Descriptor() protoreflect.EnumDescriptor {
	return file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[3].Descriptor()
}

func (MailboxError) Type() protoreflect.EnumType {
	return &file_plexspaces_v1_mailbox_mailbox_proto_enumTypes[3]
}

func (x MailboxError) Number() protoreflect.EnumNumber {
	return protoreflect.EnumNumber(x)
}

// Deprecated: Use MailboxError.Descriptor instead.
func (MailboxError) EnumDescriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{3}
}

// Mailbox configuration
//
// ## Bounded-queue semantics
// When `capacity` > 0 and the in-memory channel is used, the mailbox is bounded.
// Calls to `tell()` or `ask()` that arrive when the queue is full receive
// gRPC status `RESOURCE_EXHAUSTED` (code 8) with `retry_after_ms` set in the
// trailing metadata so clients know how long to back off.
//
// Persistent backends (Redis, Kafka, SQS) are inherently unbounded by default;
// set `capacity` there only if the backend supports it.
//
// ## Environment variable overrides
// All numeric limits can be overridden at runtime via environment variables:
//
//	PLEXSPACES_MAILBOX_CAPACITY          → capacity
//	PLEXSPACES_MAILBOX_MAX_CAPACITY      → max_capacity (hard upper bound)
//	PLEXSPACES_MAILBOX_RETRY_AFTER_MS    → retry_after_ms (backpressure hint)
//
// These are read once at node startup. Useful in k8s/Docker via the env: block.
type MailboxConfig struct {
	state protoimpl.MessageState `protogen:"open.v1"`
	// Type of mailbox
	MailboxType MailboxType `protobuf:"varint,1,opt,name=mailbox_type,json=mailboxType,proto3,enum=plexspaces.mailbox.v1.MailboxType" json:"mailbox_type,omitempty"`
	// Maximum queue capacity for in-memory channels (0 = use max_capacity or default 10,000).
	// Ignored for persistent backends (Redis, Kafka, SQS).
	// Override via env: PLEXSPACES_MAILBOX_CAPACITY
	Capacity uint32 `protobuf:"varint,2,opt,name=capacity,proto3" json:"capacity,omitempty"`
	// Hard upper bound on queue depth (applies to in-memory channels only).
	// 0 = use the node default (10,000). Cannot exceed 10,000,000.
	// When this limit is reached, `tell()` and `ask()` return RESOURCE_EXHAUSTED.
	// Override via env: PLEXSPACES_MAILBOX_MAX_CAPACITY
	MaxCapacity uint32 `protobuf:"varint,3,opt,name=max_capacity,json=maxCapacity,proto3" json:"max_capacity,omitempty"`
	// Backpressure strategy when queue is full
	BackpressureStrategy v1.BackpressureStrategy `protobuf:"varint,4,opt,name=backpressure_strategy,json=backpressureStrategy,proto3,enum=plexspaces.common.v1.BackpressureStrategy" json:"backpressure_strategy,omitempty"`
	// How long (ms) to suggest callers wait before retrying after RESOURCE_EXHAUSTED.
	// Sent in the `retry-after-ms` gRPC trailing metadata field.
	// Default 0 → 100 ms. Override via env: PLEXSPACES_MAILBOX_RETRY_AFTER_MS
	RetryAfterMs uint64 `protobuf:"varint,5,opt,name=retry_after_ms,json=retryAfterMs,proto3" json:"retry_after_ms,omitempty"`
	// Message timeout (how long messages wait before being dropped)
	MessageTimeout *durationpb.Duration `protobuf:"bytes,6,opt,name=message_timeout,json=messageTimeout,proto3" json:"message_timeout,omitempty"`
	// Enable priority-based processing
	EnablePriority bool `protobuf:"varint,7,opt,name=enable_priority,json=enablePriority,proto3" json:"enable_priority,omitempty"`
	// Enable message deduplication (requires idempotency_key on messages)
	EnableDeduplication bool `protobuf:"varint,8,opt,name=enable_deduplication,json=enableDeduplication,proto3" json:"enable_deduplication,omitempty"`
	// Deduplication window
	DeduplicationWindow *durationpb.Duration `protobuf:"bytes,9,opt,name=deduplication_window,json=deduplicationWindow,proto3" json:"deduplication_window,omitempty"`
	// Ordering strategy (how messages are ordered)
	OrderingStrategy OrderingStrategy `protobuf:"varint,10,opt,name=ordering_strategy,json=orderingStrategy,proto3,enum=plexspaces.mailbox.v1.OrderingStrategy" json:"ordering_strategy,omitempty"`
	// Channel provider implementation (defaults to IN_MEMORY if not specified)
	ChannelProvider channel.ChannelProvider `protobuf:"varint,11,opt,name=channel_provider,json=channelProvider,proto3,enum=plexspaces.channel.v1.ChannelProvider" json:"channel_provider,omitempty"`
	// Channel-specific configuration (optional, backend-specific)
	ChannelConfig *channel.ChannelConfig `protobuf:"bytes,12,opt,name=channel_config,json=channelConfig,proto3" json:"channel_config,omitempty"`
	// Metadata
	Metadata map[string]string `protobuf:"bytes,13,rep,name=metadata,proto3" json:"metadata,omitempty" protobuf_key:"bytes,1,opt,name=key" protobuf_val:"bytes,2,opt,name=value"`
	// Idempotency store configuration for this mailbox.
	// When set, overrides the node-level IdempotencyConfig for this specific mailbox.
	// Omit to inherit node-level settings (recommended).
	Idempotency   *common.IdempotencyConfig `protobuf:"bytes,14,opt,name=idempotency,proto3" json:"idempotency,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *MailboxConfig) Reset() {
	*x = MailboxConfig{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[0]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *MailboxConfig) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*MailboxConfig) ProtoMessage() {}

func (x *MailboxConfig) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[0]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use MailboxConfig.ProtoReflect.Descriptor instead.
func (*MailboxConfig) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{0}
}

func (x *MailboxConfig) GetMailboxType() MailboxType {
	if x != nil {
		return x.MailboxType
	}
	return MailboxType_MAILBOX_TYPE_UNSPECIFIED
}

func (x *MailboxConfig) GetCapacity() uint32 {
	if x != nil {
		return x.Capacity
	}
	return 0
}

func (x *MailboxConfig) GetMaxCapacity() uint32 {
	if x != nil {
		return x.MaxCapacity
	}
	return 0
}

func (x *MailboxConfig) GetBackpressureStrategy() v1.BackpressureStrategy {
	if x != nil {
		return x.BackpressureStrategy
	}
	return v1.BackpressureStrategy(0)
}

func (x *MailboxConfig) GetRetryAfterMs() uint64 {
	if x != nil {
		return x.RetryAfterMs
	}
	return 0
}

func (x *MailboxConfig) GetMessageTimeout() *durationpb.Duration {
	if x != nil {
		return x.MessageTimeout
	}
	return nil
}

func (x *MailboxConfig) GetEnablePriority() bool {
	if x != nil {
		return x.EnablePriority
	}
	return false
}

func (x *MailboxConfig) GetEnableDeduplication() bool {
	if x != nil {
		return x.EnableDeduplication
	}
	return false
}

func (x *MailboxConfig) GetDeduplicationWindow() *durationpb.Duration {
	if x != nil {
		return x.DeduplicationWindow
	}
	return nil
}

func (x *MailboxConfig) GetOrderingStrategy() OrderingStrategy {
	if x != nil {
		return x.OrderingStrategy
	}
	return OrderingStrategy_ORDERING_STRATEGY_UNSPECIFIED
}

func (x *MailboxConfig) GetChannelProvider() channel.ChannelProvider {
	if x != nil {
		return x.ChannelProvider
	}
	return channel.ChannelProvider(0)
}

func (x *MailboxConfig) GetChannelConfig() *channel.ChannelConfig {
	if x != nil {
		return x.ChannelConfig
	}
	return nil
}

func (x *MailboxConfig) GetMetadata() map[string]string {
	if x != nil {
		return x.Metadata
	}
	return nil
}

func (x *MailboxConfig) GetIdempotency() *common.IdempotencyConfig {
	if x != nil {
		return x.Idempotency
	}
	return nil
}

// Error detail attached to RESOURCE_EXHAUSTED responses when a mailbox is full.
// Sent as a trailing metadata value (key: "mailbox-full-bin") serialized as proto bytes.
// Clients should wait at least `retry_after_ms` milliseconds before retrying.
type MailboxFullDetail struct {
	state protoimpl.MessageState `protogen:"open.v1"`
	// Suggested back-off before retrying, in milliseconds.
	// 0 means use a sensible default (e.g. 100 ms with jitter).
	RetryAfterMs uint64 `protobuf:"varint,1,opt,name=retry_after_ms,json=retryAfterMs,proto3" json:"retry_after_ms,omitempty"`
	// Actor whose mailbox is full.
	ActorId string `protobuf:"bytes,2,opt,name=actor_id,json=actorId,proto3" json:"actor_id,omitempty"`
	// Current queue depth at the time of the error.
	CurrentDepth uint32 `protobuf:"varint,3,opt,name=current_depth,json=currentDepth,proto3" json:"current_depth,omitempty"`
	// Configured max capacity.
	MaxCapacity   uint32 `protobuf:"varint,4,opt,name=max_capacity,json=maxCapacity,proto3" json:"max_capacity,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *MailboxFullDetail) Reset() {
	*x = MailboxFullDetail{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[1]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *MailboxFullDetail) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*MailboxFullDetail) ProtoMessage() {}

func (x *MailboxFullDetail) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[1]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use MailboxFullDetail.ProtoReflect.Descriptor instead.
func (*MailboxFullDetail) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{1}
}

func (x *MailboxFullDetail) GetRetryAfterMs() uint64 {
	if x != nil {
		return x.RetryAfterMs
	}
	return 0
}

func (x *MailboxFullDetail) GetActorId() string {
	if x != nil {
		return x.ActorId
	}
	return ""
}

func (x *MailboxFullDetail) GetCurrentDepth() uint32 {
	if x != nil {
		return x.CurrentDepth
	}
	return 0
}

func (x *MailboxFullDetail) GetMaxCapacity() uint32 {
	if x != nil {
		return x.MaxCapacity
	}
	return 0
}

// Mailbox statistics
type MailboxStats struct {
	state protoimpl.MessageState `protogen:"open.v1"`
	// Actor this mailbox belongs to
	ActorId string `protobuf:"bytes,1,opt,name=actor_id,json=actorId,proto3" json:"actor_id,omitempty"`
	// Current queue depth
	CurrentDepth uint32 `protobuf:"varint,2,opt,name=current_depth,json=currentDepth,proto3" json:"current_depth,omitempty"`
	// Maximum depth reached
	MaxDepth uint32 `protobuf:"varint,3,opt,name=max_depth,json=maxDepth,proto3" json:"max_depth,omitempty"`
	// Total messages enqueued
	TotalEnqueued uint64 `protobuf:"varint,4,opt,name=total_enqueued,json=totalEnqueued,proto3" json:"total_enqueued,omitempty"`
	// Total messages dequeued
	TotalDequeued uint64 `protobuf:"varint,5,opt,name=total_dequeued,json=totalDequeued,proto3" json:"total_dequeued,omitempty"`
	// Total messages dropped
	TotalDropped uint64 `protobuf:"varint,6,opt,name=total_dropped,json=totalDropped,proto3" json:"total_dropped,omitempty"`
	// Total messages timed out
	TotalTimedOut uint64 `protobuf:"varint,7,opt,name=total_timed_out,json=totalTimedOut,proto3" json:"total_timed_out,omitempty"`
	// Average wait time
	AvgWaitTime *durationpb.Duration `protobuf:"bytes,8,opt,name=avg_wait_time,json=avgWaitTime,proto3" json:"avg_wait_time,omitempty"`
	// Oldest message timestamp
	OldestMessageAt *timestamppb.Timestamp `protobuf:"bytes,9,opt,name=oldest_message_at,json=oldestMessageAt,proto3" json:"oldest_message_at,omitempty"`
	// Last update timestamp
	UpdatedAt     *timestamppb.Timestamp `protobuf:"bytes,10,opt,name=updated_at,json=updatedAt,proto3" json:"updated_at,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *MailboxStats) Reset() {
	*x = MailboxStats{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[2]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *MailboxStats) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*MailboxStats) ProtoMessage() {}

func (x *MailboxStats) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[2]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use MailboxStats.ProtoReflect.Descriptor instead.
func (*MailboxStats) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{2}
}

func (x *MailboxStats) GetActorId() string {
	if x != nil {
		return x.ActorId
	}
	return ""
}

func (x *MailboxStats) GetCurrentDepth() uint32 {
	if x != nil {
		return x.CurrentDepth
	}
	return 0
}

func (x *MailboxStats) GetMaxDepth() uint32 {
	if x != nil {
		return x.MaxDepth
	}
	return 0
}

func (x *MailboxStats) GetTotalEnqueued() uint64 {
	if x != nil {
		return x.TotalEnqueued
	}
	return 0
}

func (x *MailboxStats) GetTotalDequeued() uint64 {
	if x != nil {
		return x.TotalDequeued
	}
	return 0
}

func (x *MailboxStats) GetTotalDropped() uint64 {
	if x != nil {
		return x.TotalDropped
	}
	return 0
}

func (x *MailboxStats) GetTotalTimedOut() uint64 {
	if x != nil {
		return x.TotalTimedOut
	}
	return 0
}

func (x *MailboxStats) GetAvgWaitTime() *durationpb.Duration {
	if x != nil {
		return x.AvgWaitTime
	}
	return nil
}

func (x *MailboxStats) GetOldestMessageAt() *timestamppb.Timestamp {
	if x != nil {
		return x.OldestMessageAt
	}
	return nil
}

func (x *MailboxStats) GetUpdatedAt() *timestamppb.Timestamp {
	if x != nil {
		return x.UpdatedAt
	}
	return nil
}

type UpdateMailboxConfigRequest struct {
	state         protoimpl.MessageState `protogen:"open.v1"`
	RequestId     string                 `protobuf:"bytes,1,opt,name=request_id,json=requestId,proto3" json:"request_id,omitempty"`
	ActorId       string                 `protobuf:"bytes,2,opt,name=actor_id,json=actorId,proto3" json:"actor_id,omitempty"`
	Config        *MailboxConfig         `protobuf:"bytes,3,opt,name=config,proto3" json:"config,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *UpdateMailboxConfigRequest) Reset() {
	*x = UpdateMailboxConfigRequest{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[3]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *UpdateMailboxConfigRequest) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*UpdateMailboxConfigRequest) ProtoMessage() {}

func (x *UpdateMailboxConfigRequest) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[3]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use UpdateMailboxConfigRequest.ProtoReflect.Descriptor instead.
func (*UpdateMailboxConfigRequest) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{3}
}

func (x *UpdateMailboxConfigRequest) GetRequestId() string {
	if x != nil {
		return x.RequestId
	}
	return ""
}

func (x *UpdateMailboxConfigRequest) GetActorId() string {
	if x != nil {
		return x.ActorId
	}
	return ""
}

func (x *UpdateMailboxConfigRequest) GetConfig() *MailboxConfig {
	if x != nil {
		return x.Config
	}
	return nil
}

type PurgeMailboxRequest struct {
	state         protoimpl.MessageState `protogen:"open.v1"`
	RequestId     string                 `protobuf:"bytes,1,opt,name=request_id,json=requestId,proto3" json:"request_id,omitempty"`
	ActorId       string                 `protobuf:"bytes,2,opt,name=actor_id,json=actorId,proto3" json:"actor_id,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *PurgeMailboxRequest) Reset() {
	*x = PurgeMailboxRequest{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[4]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *PurgeMailboxRequest) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*PurgeMailboxRequest) ProtoMessage() {}

func (x *PurgeMailboxRequest) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[4]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use PurgeMailboxRequest.ProtoReflect.Descriptor instead.
func (*PurgeMailboxRequest) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{4}
}

func (x *PurgeMailboxRequest) GetRequestId() string {
	if x != nil {
		return x.RequestId
	}
	return ""
}

func (x *PurgeMailboxRequest) GetActorId() string {
	if x != nil {
		return x.ActorId
	}
	return ""
}

type PurgeMailboxResponse struct {
	state          protoimpl.MessageState `protogen:"open.v1"`
	RequestId      string                 `protobuf:"bytes,1,opt,name=request_id,json=requestId,proto3" json:"request_id,omitempty"`
	MessagesPurged uint32                 `protobuf:"varint,2,opt,name=messages_purged,json=messagesPurged,proto3" json:"messages_purged,omitempty"`
	unknownFields  protoimpl.UnknownFields
	sizeCache      protoimpl.SizeCache
}

func (x *PurgeMailboxResponse) Reset() {
	*x = PurgeMailboxResponse{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[5]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *PurgeMailboxResponse) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*PurgeMailboxResponse) ProtoMessage() {}

func (x *PurgeMailboxResponse) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[5]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use PurgeMailboxResponse.ProtoReflect.Descriptor instead.
func (*PurgeMailboxResponse) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{5}
}

func (x *PurgeMailboxResponse) GetRequestId() string {
	if x != nil {
		return x.RequestId
	}
	return ""
}

func (x *PurgeMailboxResponse) GetMessagesPurged() uint32 {
	if x != nil {
		return x.MessagesPurged
	}
	return 0
}

type ListMailboxesRequest struct {
	state protoimpl.MessageState `protogen:"open.v1"`
	// Optional filter
	RequestId     string `protobuf:"bytes,1,opt,name=request_id,json=requestId,proto3" json:"request_id,omitempty"`
	Namespace     string `protobuf:"bytes,2,opt,name=namespace,proto3" json:"namespace,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *ListMailboxesRequest) Reset() {
	*x = ListMailboxesRequest{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[6]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *ListMailboxesRequest) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*ListMailboxesRequest) ProtoMessage() {}

func (x *ListMailboxesRequest) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[6]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use ListMailboxesRequest.ProtoReflect.Descriptor instead.
func (*ListMailboxesRequest) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{6}
}

func (x *ListMailboxesRequest) GetRequestId() string {
	if x != nil {
		return x.RequestId
	}
	return ""
}

func (x *ListMailboxesRequest) GetNamespace() string {
	if x != nil {
		return x.Namespace
	}
	return ""
}

type ListMailboxesResponse struct {
	state         protoimpl.MessageState `protogen:"open.v1"`
	RequestId     string                 `protobuf:"bytes,1,opt,name=request_id,json=requestId,proto3" json:"request_id,omitempty"`
	Mailboxes     []*MailboxInfo         `protobuf:"bytes,2,rep,name=mailboxes,proto3" json:"mailboxes,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *ListMailboxesResponse) Reset() {
	*x = ListMailboxesResponse{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[7]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *ListMailboxesResponse) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*ListMailboxesResponse) ProtoMessage() {}

func (x *ListMailboxesResponse) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[7]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use ListMailboxesResponse.ProtoReflect.Descriptor instead.
func (*ListMailboxesResponse) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{7}
}

func (x *ListMailboxesResponse) GetRequestId() string {
	if x != nil {
		return x.RequestId
	}
	return ""
}

func (x *ListMailboxesResponse) GetMailboxes() []*MailboxInfo {
	if x != nil {
		return x.Mailboxes
	}
	return nil
}

type MailboxInfo struct {
	state         protoimpl.MessageState `protogen:"open.v1"`
	ActorId       string                 `protobuf:"bytes,1,opt,name=actor_id,json=actorId,proto3" json:"actor_id,omitempty"`
	Config        *MailboxConfig         `protobuf:"bytes,2,opt,name=config,proto3" json:"config,omitempty"`
	Stats         *MailboxStats          `protobuf:"bytes,3,opt,name=stats,proto3" json:"stats,omitempty"`
	unknownFields protoimpl.UnknownFields
	sizeCache     protoimpl.SizeCache
}

func (x *MailboxInfo) Reset() {
	*x = MailboxInfo{}
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[8]
	ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
	ms.StoreMessageInfo(mi)
}

func (x *MailboxInfo) String() string {
	return protoimpl.X.MessageStringOf(x)
}

func (*MailboxInfo) ProtoMessage() {}

func (x *MailboxInfo) ProtoReflect() protoreflect.Message {
	mi := &file_plexspaces_v1_mailbox_mailbox_proto_msgTypes[8]
	if x != nil {
		ms := protoimpl.X.MessageStateOf(protoimpl.Pointer(x))
		if ms.LoadMessageInfo() == nil {
			ms.StoreMessageInfo(mi)
		}
		return ms
	}
	return mi.MessageOf(x)
}

// Deprecated: Use MailboxInfo.ProtoReflect.Descriptor instead.
func (*MailboxInfo) Descriptor() ([]byte, []int) {
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP(), []int{8}
}

func (x *MailboxInfo) GetActorId() string {
	if x != nil {
		return x.ActorId
	}
	return ""
}

func (x *MailboxInfo) GetConfig() *MailboxConfig {
	if x != nil {
		return x.Config
	}
	return nil
}

func (x *MailboxInfo) GetStats() *MailboxStats {
	if x != nil {
		return x.Stats
	}
	return nil
}

var File_plexspaces_v1_mailbox_mailbox_proto protoreflect.FileDescriptor

const file_plexspaces_v1_mailbox_mailbox_proto_rawDesc = "" +
	"\n" +
	"#plexspaces/v1/mailbox/mailbox.proto\x12\x15plexspaces.mailbox.v1\x1a\x1bbuf/validate/validate.proto\x1a\x1fgoogle/api/field_behavior.proto\x1a\x1egoogle/protobuf/duration.proto\x1a\x1fgoogle/protobuf/timestamp.proto\x1a#plexspaces/v1/channel/channel.proto\x1a\x1aplexspaces/v1/common.proto\x1a&plexspaces/v1/common/idempotency.proto\x1a.protoc-gen-openapiv2/options/annotations.proto\"\xac\t\n" +
	"\rMailboxConfig\x12J\n" +
	"\fmailbox_type\x18\x01 \x01(\x0e2\".plexspaces.mailbox.v1.MailboxTypeB\x03\xe0A\x01R\vmailboxType\x12)\n" +
	"\bcapacity\x18\x02 \x01(\rB\r\xe0A\x01\xbaH\a*\x05\x18\x80\xad\xe2\x04R\bcapacity\x120\n" +
	"\fmax_capacity\x18\x03 \x01(\rB\r\xe0A\x01\xbaH\a*\x05\x18\x80\xad\xe2\x04R\vmaxCapacity\x12d\n" +
	"\x15backpressure_strategy\x18\x04 \x01(\x0e2*.plexspaces.common.v1.BackpressureStrategyB\x03\xe0A\x01R\x14backpressureStrategy\x122\n" +
	"\x0eretry_after_ms\x18\x05 \x01(\x04B\f\xe0A\x01\xbaH\x062\x04\x18\xe0\xd4\x03R\fretryAfterMs\x12G\n" +
	"\x0fmessage_timeout\x18\x06 \x01(\v2\x19.google.protobuf.DurationB\x03\xe0A\x01R\x0emessageTimeout\x12,\n" +
	"\x0fenable_priority\x18\a \x01(\bB\x03\xe0A\x01R\x0eenablePriority\x126\n" +
	"\x14enable_deduplication\x18\b \x01(\bB\x03\xe0A\x01R\x13enableDeduplication\x12Q\n" +
	"\x14deduplication_window\x18\t \x01(\v2\x19.google.protobuf.DurationB\x03\xe0A\x01R\x13deduplicationWindow\x12Y\n" +
	"\x11ordering_strategy\x18\n" +
	" \x01(\x0e2'.plexspaces.mailbox.v1.OrderingStrategyB\x03\xe0A\x01R\x10orderingStrategy\x12V\n" +
	"\x10channel_provider\x18\v \x01(\x0e2&.plexspaces.channel.v1.ChannelProviderB\x03\xe0A\x01R\x0fchannelProvider\x12P\n" +
	"\x0echannel_config\x18\f \x01(\v2$.plexspaces.channel.v1.ChannelConfigB\x03\xe0A\x01R\rchannelConfig\x12N\n" +
	"\bmetadata\x18\r \x03(\v22.plexspaces.mailbox.v1.MailboxConfig.MetadataEntryR\bmetadata\x12N\n" +
	"\vidempotency\x18\x0e \x01(\v2'.plexspaces.common.v1.IdempotencyConfigB\x03\xe0A\x01R\vidempotency\x1a;\n" +
	"\rMetadataEntry\x12\x10\n" +
	"\x03key\x18\x01 \x01(\tR\x03key\x12\x14\n" +
	"\x05value\x18\x02 \x01(\tR\x05value:\x028\x01:t\x92Aq\n" +
	"o*\rMailboxConfig2^Configuration for actor mailboxes. Controls capacity, ordering, backpressure, and idempotency.\"\x95\x02\n" +
	"\x11MailboxFullDetail\x12$\n" +
	"\x0eretry_after_ms\x18\x01 \x01(\x04R\fretryAfterMs\x12\x19\n" +
	"\bactor_id\x18\x02 \x01(\tR\aactorId\x12#\n" +
	"\rcurrent_depth\x18\x03 \x01(\rR\fcurrentDepth\x12!\n" +
	"\fmax_capacity\x18\x04 \x01(\rR\vmaxCapacity:w\x92At\n" +
	"r*\x11MailboxFullDetail2]Attached to RESOURCE_EXHAUSTED when a mailbox is full. Read retry_after_ms for back-off hint.\"\xc8\x03\n" +
	"\fMailboxStats\x12\x19\n" +
	"\bactor_id\x18\x01 \x01(\tR\aactorId\x12#\n" +
	"\rcurrent_depth\x18\x02 \x01(\rR\fcurrentDepth\x12\x1b\n" +
	"\tmax_depth\x18\x03 \x01(\rR\bmaxDepth\x12%\n" +
	"\x0etotal_enqueued\x18\x04 \x01(\x04R\rtotalEnqueued\x12%\n" +
	"\x0etotal_dequeued\x18\x05 \x01(\x04R\rtotalDequeued\x12#\n" +
	"\rtotal_dropped\x18\x06 \x01(\x04R\ftotalDropped\x12&\n" +
	"\x0ftotal_timed_out\x18\a \x01(\x04R\rtotalTimedOut\x12=\n" +
	"\ravg_wait_time\x18\b \x01(\v2\x19.google.protobuf.DurationR\vavgWaitTime\x12F\n" +
	"\x11oldest_message_at\x18\t \x01(\v2\x1a.google.protobuf.TimestampR\x0foldestMessageAt\x129\n" +
	"\n" +
	"updated_at\x18\n" +
	" \x01(\v2\x1a.google.protobuf.TimestampR\tupdatedAt\"\x9d\x01\n" +
	"\x1aUpdateMailboxConfigRequest\x12&\n" +
	"\n" +
	"request_id\x18\x01 \x01(\tB\a\xbaH\x04r\x02\x18(R\trequestId\x12\x19\n" +
	"\bactor_id\x18\x02 \x01(\tR\aactorId\x12<\n" +
	"\x06config\x18\x03 \x01(\v2$.plexspaces.mailbox.v1.MailboxConfigR\x06config\"X\n" +
	"\x13PurgeMailboxRequest\x12&\n" +
	"\n" +
	"request_id\x18\x01 \x01(\tB\a\xbaH\x04r\x02\x18(R\trequestId\x12\x19\n" +
	"\bactor_id\x18\x02 \x01(\tR\aactorId\"g\n" +
	"\x14PurgeMailboxResponse\x12&\n" +
	"\n" +
	"request_id\x18\x01 \x01(\tB\a\xbaH\x04r\x02\x18(R\trequestId\x12'\n" +
	"\x0fmessages_purged\x18\x02 \x01(\rR\x0emessagesPurged\"\\\n" +
	"\x14ListMailboxesRequest\x12&\n" +
	"\n" +
	"request_id\x18\x01 \x01(\tB\a\xbaH\x04r\x02\x18(R\trequestId\x12\x1c\n" +
	"\tnamespace\x18\x02 \x01(\tR\tnamespace\"\x81\x01\n" +
	"\x15ListMailboxesResponse\x12&\n" +
	"\n" +
	"request_id\x18\x01 \x01(\tB\a\xbaH\x04r\x02\x18(R\trequestId\x12@\n" +
	"\tmailboxes\x18\x02 \x03(\v2\".plexspaces.mailbox.v1.MailboxInfoR\tmailboxes\"\xa1\x01\n" +
	"\vMailboxInfo\x12\x19\n" +
	"\bactor_id\x18\x01 \x01(\tR\aactorId\x12<\n" +
	"\x06config\x18\x02 \x01(\v2$.plexspaces.mailbox.v1.MailboxConfigR\x06config\x129\n" +
	"\x05stats\x18\x03 \x01(\v2#.plexspaces.mailbox.v1.MailboxStatsR\x05stats*_\n" +
	"\vMailboxType\x12\x1c\n" +
	"\x18MAILBOX_TYPE_UNSPECIFIED\x10\x00\x12\b\n" +
	"\x04FIFO\x10\x01\x12\f\n" +
	"\bPRIORITY\x10\x02\x12\v\n" +
	"\aBOUNDED\x10\x03\x12\r\n" +
	"\tUNBOUNDED\x10\x04*w\n" +
	"\x0fMessagePriority\x12 \n" +
	"\x1cMESSAGE_PRIORITY_UNSPECIFIED\x10\x00\x12\n" +
	"\n" +
	"\x06LOWEST\x10\x01\x12\a\n" +
	"\x03LOW\x10\x02\x12\n" +
	"\n" +
	"\x06NORMAL\x10\x03\x12\b\n" +
	"\x04HIGH\x10\x04\x12\v\n" +
	"\aHIGHEST\x10\x05\x12\n" +
	"\n" +
	"\x06SYSTEM\x10\n" +
	"*\x87\x01\n" +
	"\x10OrderingStrategy\x12!\n" +
	"\x1dORDERING_STRATEGY_UNSPECIFIED\x10\x00\x12\x11\n" +
	"\rORDERING_FIFO\x10\x01\x12\x15\n" +
	"\x11ORDERING_PRIORITY\x10\x02\x12\x11\n" +
	"\rORDERING_LIFO\x10\x03\x12\x13\n" +
	"\x0fORDERING_RANDOM\x10\x04*\xa0\x02\n" +
	"\fMailboxError\x12\x1d\n" +
	"\x19MAILBOX_ERROR_UNSPECIFIED\x10\x00\x12\x1b\n" +
	"\x17MAILBOX_ERROR_NOT_FOUND\x10\x01\x12\x16\n" +
	"\x12MAILBOX_ERROR_FULL\x10\x02\x12\x19\n" +
	"\x15MAILBOX_ERROR_TIMEOUT\x10\x03\x12 \n" +
	"\x1cMAILBOX_ERROR_INVALID_CONFIG\x10\x04\x12\x19\n" +
	"\x15MAILBOX_ERROR_STORAGE\x10\x05\x12\x1f\n" +
	"\x1bMAILBOX_ERROR_SERIALIZATION\x10\x06\x12)\n" +
	"%MAILBOX_ERROR_PERSISTENCE_UNAVAILABLE\x10\a\x12\x18\n" +
	"\x14MAILBOX_ERROR_CLOSED\x10\bB\xf6\x01\n" +
	"\x19com.plexspaces.mailbox.v1B\fMailboxProtoP\x01ZUgithub.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/mailbox;mailboxv1\xa2\x02\x03PMX\xaa\x02\x15Plexspaces.Mailbox.V1\xca\x02\x15Plexspaces\\Mailbox\\V1\xe2\x02!Plexspaces\\Mailbox\\V1\\GPBMetadata\xea\x02\x17Plexspaces::Mailbox::V1b\x06proto3"

var (
	file_plexspaces_v1_mailbox_mailbox_proto_rawDescOnce sync.Once
	file_plexspaces_v1_mailbox_mailbox_proto_rawDescData []byte
)

func file_plexspaces_v1_mailbox_mailbox_proto_rawDescGZIP() []byte {
	file_plexspaces_v1_mailbox_mailbox_proto_rawDescOnce.Do(func() {
		file_plexspaces_v1_mailbox_mailbox_proto_rawDescData = protoimpl.X.CompressGZIP(unsafe.Slice(unsafe.StringData(file_plexspaces_v1_mailbox_mailbox_proto_rawDesc), len(file_plexspaces_v1_mailbox_mailbox_proto_rawDesc)))
	})
	return file_plexspaces_v1_mailbox_mailbox_proto_rawDescData
}

var file_plexspaces_v1_mailbox_mailbox_proto_enumTypes = make([]protoimpl.EnumInfo, 4)
var file_plexspaces_v1_mailbox_mailbox_proto_msgTypes = make([]protoimpl.MessageInfo, 10)
var file_plexspaces_v1_mailbox_mailbox_proto_goTypes = []any{
	(MailboxType)(0),                   // 0: plexspaces.mailbox.v1.MailboxType
	(MessagePriority)(0),               // 1: plexspaces.mailbox.v1.MessagePriority
	(OrderingStrategy)(0),              // 2: plexspaces.mailbox.v1.OrderingStrategy
	(MailboxError)(0),                  // 3: plexspaces.mailbox.v1.MailboxError
	(*MailboxConfig)(nil),              // 4: plexspaces.mailbox.v1.MailboxConfig
	(*MailboxFullDetail)(nil),          // 5: plexspaces.mailbox.v1.MailboxFullDetail
	(*MailboxStats)(nil),               // 6: plexspaces.mailbox.v1.MailboxStats
	(*UpdateMailboxConfigRequest)(nil), // 7: plexspaces.mailbox.v1.UpdateMailboxConfigRequest
	(*PurgeMailboxRequest)(nil),        // 8: plexspaces.mailbox.v1.PurgeMailboxRequest
	(*PurgeMailboxResponse)(nil),       // 9: plexspaces.mailbox.v1.PurgeMailboxResponse
	(*ListMailboxesRequest)(nil),       // 10: plexspaces.mailbox.v1.ListMailboxesRequest
	(*ListMailboxesResponse)(nil),      // 11: plexspaces.mailbox.v1.ListMailboxesResponse
	(*MailboxInfo)(nil),                // 12: plexspaces.mailbox.v1.MailboxInfo
	nil,                                // 13: plexspaces.mailbox.v1.MailboxConfig.MetadataEntry
	(v1.BackpressureStrategy)(0),       // 14: plexspaces.common.v1.BackpressureStrategy
	(*durationpb.Duration)(nil),        // 15: google.protobuf.Duration
	(channel.ChannelProvider)(0),       // 16: plexspaces.channel.v1.ChannelProvider
	(*channel.ChannelConfig)(nil),      // 17: plexspaces.channel.v1.ChannelConfig
	(*common.IdempotencyConfig)(nil),   // 18: plexspaces.common.v1.IdempotencyConfig
	(*timestamppb.Timestamp)(nil),      // 19: google.protobuf.Timestamp
}
var file_plexspaces_v1_mailbox_mailbox_proto_depIdxs = []int32{
	0,  // 0: plexspaces.mailbox.v1.MailboxConfig.mailbox_type:type_name -> plexspaces.mailbox.v1.MailboxType
	14, // 1: plexspaces.mailbox.v1.MailboxConfig.backpressure_strategy:type_name -> plexspaces.common.v1.BackpressureStrategy
	15, // 2: plexspaces.mailbox.v1.MailboxConfig.message_timeout:type_name -> google.protobuf.Duration
	15, // 3: plexspaces.mailbox.v1.MailboxConfig.deduplication_window:type_name -> google.protobuf.Duration
	2,  // 4: plexspaces.mailbox.v1.MailboxConfig.ordering_strategy:type_name -> plexspaces.mailbox.v1.OrderingStrategy
	16, // 5: plexspaces.mailbox.v1.MailboxConfig.channel_provider:type_name -> plexspaces.channel.v1.ChannelProvider
	17, // 6: plexspaces.mailbox.v1.MailboxConfig.channel_config:type_name -> plexspaces.channel.v1.ChannelConfig
	13, // 7: plexspaces.mailbox.v1.MailboxConfig.metadata:type_name -> plexspaces.mailbox.v1.MailboxConfig.MetadataEntry
	18, // 8: plexspaces.mailbox.v1.MailboxConfig.idempotency:type_name -> plexspaces.common.v1.IdempotencyConfig
	15, // 9: plexspaces.mailbox.v1.MailboxStats.avg_wait_time:type_name -> google.protobuf.Duration
	19, // 10: plexspaces.mailbox.v1.MailboxStats.oldest_message_at:type_name -> google.protobuf.Timestamp
	19, // 11: plexspaces.mailbox.v1.MailboxStats.updated_at:type_name -> google.protobuf.Timestamp
	4,  // 12: plexspaces.mailbox.v1.UpdateMailboxConfigRequest.config:type_name -> plexspaces.mailbox.v1.MailboxConfig
	12, // 13: plexspaces.mailbox.v1.ListMailboxesResponse.mailboxes:type_name -> plexspaces.mailbox.v1.MailboxInfo
	4,  // 14: plexspaces.mailbox.v1.MailboxInfo.config:type_name -> plexspaces.mailbox.v1.MailboxConfig
	6,  // 15: plexspaces.mailbox.v1.MailboxInfo.stats:type_name -> plexspaces.mailbox.v1.MailboxStats
	16, // [16:16] is the sub-list for method output_type
	16, // [16:16] is the sub-list for method input_type
	16, // [16:16] is the sub-list for extension type_name
	16, // [16:16] is the sub-list for extension extendee
	0,  // [0:16] is the sub-list for field type_name
}

func init() { file_plexspaces_v1_mailbox_mailbox_proto_init() }
func file_plexspaces_v1_mailbox_mailbox_proto_init() {
	if File_plexspaces_v1_mailbox_mailbox_proto != nil {
		return
	}
	type x struct{}
	out := protoimpl.TypeBuilder{
		File: protoimpl.DescBuilder{
			GoPackagePath: reflect.TypeOf(x{}).PkgPath(),
			RawDescriptor: unsafe.Slice(unsafe.StringData(file_plexspaces_v1_mailbox_mailbox_proto_rawDesc), len(file_plexspaces_v1_mailbox_mailbox_proto_rawDesc)),
			NumEnums:      4,
			NumMessages:   10,
			NumExtensions: 0,
			NumServices:   0,
		},
		GoTypes:           file_plexspaces_v1_mailbox_mailbox_proto_goTypes,
		DependencyIndexes: file_plexspaces_v1_mailbox_mailbox_proto_depIdxs,
		EnumInfos:         file_plexspaces_v1_mailbox_mailbox_proto_enumTypes,
		MessageInfos:      file_plexspaces_v1_mailbox_mailbox_proto_msgTypes,
	}.Build()
	File_plexspaces_v1_mailbox_mailbox_proto = out.File
	file_plexspaces_v1_mailbox_mailbox_proto_goTypes = nil
	file_plexspaces_v1_mailbox_mailbox_proto_depIdxs = nil
}
