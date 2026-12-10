// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

export type BehaviorType = 'GenServer' | 'GenEvent' | 'GenStateMachine' | 'Workflow';
export type InvocationType = 'call' | 'cast';

export interface HandlerMetadata {
  methodName: string;
  msgTypes: string[];
  invocation: InvocationType;
}

export interface ActorDefinitionMetadata {
  behaviorType: BehaviorType;
  facets: string[];
  handlers: Record<string, HandlerMetadata>;
  runHandler?: string;
  signalHandlers: Record<string, string>;
  queryHandlers: Record<string, string>;
  fsmStates?: string[];
  fsmInitial?: string;
}

const ACTOR_METADATA = Symbol.for('plexspaces.actor.metadata');

// Metadata whose behavior type was set by an explicit @actor-style decorator, not by default.
const explicitBehavior = new WeakSet<ActorDefinitionMetadata>();
// Classes whose static FSM declarations were already applied.
const appliedStatics = new WeakSet<object>();

function cloneMetadata(source: ActorDefinitionMetadata): ActorDefinitionMetadata {
  const copy: ActorDefinitionMetadata = {
    ...source,
    facets: [...source.facets],
    handlers: Object.fromEntries(
      Object.entries(source.handlers).map(([k, h]) => [k, { ...h, msgTypes: [...h.msgTypes] }]),
    ),
    signalHandlers: { ...source.signalHandlers },
    queryHandlers: { ...source.queryHandlers },
  };
  if (source.fsmStates !== undefined) copy.fsmStates = [...source.fsmStates];
  if (explicitBehavior.has(source)) explicitBehavior.add(copy);
  return copy;
}

// Own-property lookup with copy-on-write: a subclass must never mutate its parent's metadata.
function ensureMetadata(target: object): ActorDefinitionMetadata {
  const ctor = typeof target === 'function' ? target : (target as { constructor: object }).constructor;
  if (Object.prototype.hasOwnProperty.call(ctor, ACTOR_METADATA)) {
    return Reflect.get(ctor, ACTOR_METADATA) as ActorDefinitionMetadata;
  }
  const inherited = Reflect.get(ctor, ACTOR_METADATA) as ActorDefinitionMetadata | undefined;
  const created: ActorDefinitionMetadata = inherited
    ? cloneMetadata(inherited)
    : {
        behaviorType: 'GenServer',
        facets: [],
        handlers: {},
        signalHandlers: {},
        queryHandlers: {},
      };
  Reflect.set(ctor, ACTOR_METADATA, created);
  return created;
}

function actorDecorator(behaviorType: BehaviorType, facets: string[] = []) {
  return function <T extends Function>(target: T): T {
    const metadata = ensureMetadata(target);
    metadata.behaviorType = behaviorType;
    metadata.facets = [...facets];
    explicitBehavior.add(metadata);
    return target;
  };
}

export function actor(options: { facets?: string[] } = {}) {
  return actorDecorator('GenServer', options.facets ?? []);
}

export function gen_server_actor(options: { facets?: string[] } = {}) {
  return actorDecorator('GenServer', options.facets ?? []);
}

export function event_actor(options: { facets?: string[] } = {}) {
  return actorDecorator('GenEvent', options.facets ?? []);
}

// Single place that records FSM states/initial; shared by @fsm_actor and the static form.
function recordFsm(target: object, states?: readonly string[], initial?: string): void {
  const metadata = ensureMetadata(target);
  if (states !== undefined) metadata.fsmStates = [...states];
  if (initial !== undefined) metadata.fsmInitial = initial;
}

export function fsm_actor(options: { facets?: string[]; states?: string[]; initial?: string } = {}) {
  return function <T extends Function>(target: T): T {
    const result = actorDecorator('GenStateMachine', options.facets ?? [])(target);
    recordFsm(result, options.states, options.initial);
    return result;
  };
}

/**
 * Records static `FSM_STATES` / `FSM_INITIAL` of a class-based FSM actor exactly as `@fsm_actor`
 * does, once per class. Values set by the decorator win; a class with neither static is left
 * untouched. Throws if the class is explicitly decorated with a non-FSM actor decorator.
 */
export function applyStaticFsm(ctor: object): void {
  if (appliedStatics.has(ctor)) return;
  const statics = ctor as { FSM_STATES?: readonly string[]; FSM_INITIAL?: string };
  if (statics.FSM_STATES === undefined && statics.FSM_INITIAL === undefined) return;
  const metadata = ensureMetadata(ctor);
  if (metadata.behaviorType !== 'GenStateMachine') {
    if (explicitBehavior.has(metadata)) {
      const name = (ctor as { name?: string }).name ?? '<anonymous>';
      throw new Error(
        `${name} declares FSM_STATES/FSM_INITIAL but is decorated as ${metadata.behaviorType}; ` +
          'use @fsm_actor or drop the decorator',
      );
    }
    metadata.behaviorType = 'GenStateMachine';
  }
  appliedStatics.add(ctor);
  recordFsm(
    ctor,
    metadata.fsmStates === undefined ? statics.FSM_STATES : undefined,
    metadata.fsmInitial === undefined ? statics.FSM_INITIAL : undefined,
  );
}

export function workflow_actor(options: { facets?: string[] } = {}) {
  return actorDecorator('Workflow', options.facets ?? []);
}

export function handler(...msgTypes: string[]) {
  let invocation: InvocationType = 'call';
  const effectiveTypes = msgTypes.filter((value) => {
    if (value === 'call' || value === 'cast') {
      invocation = value;
      return false;
    }
    return true;
  });

  return function (target: object, propertyKey: string, _descriptor: PropertyDescriptor): void {
    const metadata = ensureMetadata(target);
    const entry: HandlerMetadata = {
      methodName: propertyKey,
      msgTypes: effectiveTypes,
      invocation,
    };
    for (const msgType of effectiveTypes) {
      metadata.handlers[msgType] = entry;
    }
  };
}

export const init_handler = handler;

export function run_handler(target: object, propertyKey: string, _descriptor: PropertyDescriptor): void {
  const metadata = ensureMetadata(target);
  metadata.runHandler = propertyKey;
}

export function signal_handler(...names: string[]) {
  return function (target: object, propertyKey: string, _descriptor: PropertyDescriptor): void {
    const metadata = ensureMetadata(target);
    for (const name of names) {
      metadata.signalHandlers[name] = propertyKey;
    }
  };
}

export function query_handler(...names: string[]) {
  return function (target: object, propertyKey: string, _descriptor: PropertyDescriptor): void {
    const metadata = ensureMetadata(target);
    for (const name of names) {
      metadata.queryHandlers[name] = propertyKey;
    }
  };
}

export function getActorDefinition(target: object): ActorDefinitionMetadata | undefined {
  const ctor = typeof target === 'function' ? target : (target as { constructor: object }).constructor;
  return Reflect.get(ctor, ACTOR_METADATA) as ActorDefinitionMetadata | undefined;
}
