The durable spec is the git-tracked node files under `apg/layers/` — one file
per authored node, FQN `<layer>.<type>.<name>` — the system of record at rest.
The graph database under `apg/.trans/` is derived: a scan rebuilds it from those
node files plus the scanned code, and there is no second derived representation
beside it.

```mermaid
classDiagram
direction TB

namespace Requirements {
    class Stakeholder
    class User
    class Requirement
    class RequirementsConstraint["Constraint"]
}

namespace Domain {
    class Group
    class Service
    class Actor
    class Entity
    class Event
    class Value
    class DomainConstraint["Constraint"]
}

namespace Solution {
    class Person
    class Role
    class Component
    class Container
    class System
    class SolutionConstraint["Constraint"]
}

namespace Implementation {
    class ImplementationConstraint["Constraint"]
    class Language
    class Module
    class File
    class Struct
    class Function
    class Agent
    class Unresolved
    class Note
}

namespace Global {
    class GlobalConstraint["Constraint"]
}

namespace TransientPlan {
    class PlanPhase
    class Task
    class Feedback
}

namespace PlannedImplementation {
    class PlannedModule["Module (planned)"]
    class PlannedFile["File (planned)"]
    class PlannedStruct["Struct (planned)"]
    class PlannedFunction["Function (planned)"]
}

%% `reviews` targets any authored node, plan artifact, or code unit (the Reviews
%% rel table's full target set, listed in the Feedback note below); this box is
%% a wildcard, not a node type.
class ReviewedNode["any node"]

%% Cardinalities:
%% 1     = exactly one
%% 1..*  = one or many
%% 0..1  = zero or one
%% 0..*  = zero or many
%% Unmarked endpoints have unspecified cardinality.

%% ==================================================
%% TIER 1 — REQUIREMENTS
%% ==================================================

Stakeholder --> "1..*" Requirement : requires
User --> "1..*" Requirement : requires
Requirement --> "0..*" Requirement : contains

%% ==================================================
%% TIER 2 — DOMAIN
%% ==================================================

%% Containment
Group --> "0..*" Group : contains
Group --> "0..*" Service : contains
Group --> "0..*" Entity : contains
Entity --> "1..*" Value : contains
Event --> "1..*" Value : contains

%% Event is a kind of Entity
Entity <|-- Event

%% Interactions — may cross Groups
Service --> "0..*" Service : calls
Actor --> "1..*" Service : calls
Service --> "0..*" Event : publishes
Service --> "0..*" Event : subscribes
Actor --> "0..*" Event : subscribes

%% Data access — private to Group
Service --> "0..*" Entity : reads
Service --> "0..*" Entity : writes

%% Requirements / domain links
Service --> "1..*" Requirement : driven-by
Actor --> "1..*" User : represents

%% ==================================================
%% TIER 3 — SOLUTION
%% ==================================================

System --> "1..*" Container : contains
Container --> "1..*" Component : contains
Person --> "1..*" Component : uses
Component --> "1" Role : is-role
Container --> "1" Role : is-role

%% Solution / domain links
Person --> "1..*" Actor : represents
Component --> "1..*" Service : realises

%% ==================================================
%% TIER 4 — IMPLEMENTATION (SCANNED)
%% ==================================================

%% Constraints
ImplementationConstraint --> "0..*" Language : applies-to

%% Containment
Language --> "0..*" Module : contains
Module --> "0..*" Module : contains
Module --> "0..*" File : contains
File --> "0..*" Struct : contains
File --> "0..*" Function : contains
Struct --> "0..*" Struct : contains
Struct --> "0..*" Function : contains

%% Dependencies
Struct --> "0..*" Struct : uses
Function --> "0..*" Struct : uses
Function --> "0..*" Function : calls

%% Unresolved references
Struct --> "0..*" Unresolved : uses
Function --> "0..*" Unresolved : uses
Function --> "0..*" Unresolved : calls

%% Attached documentation
Note --> "0..1" Module : details
Note --> "0..1" File : details
Note --> "0..1" Struct : details
Note --> "0..1" Function : details

%% Solution / implementation links
Component --> "0..*" Module : implemented-by
Component --> "0..*" File : implemented-by
Component --> "0..*" Struct : implemented-by
Component --> "0..*" Function : implemented-by

%% ==================================================
%% PLAN — TRANSIENT
%% ==================================================

PlanPhase --> "1..*" Task : contains
Task --> "1" Agent : assigned-to
Task --> "1" Component : implements

%% Module operations
Task --> "0..1" Module : module_modify
Task --> "0..1" Module : module_delete
Task --> "0..1" Module : module_move
Task --> "0..1" Module : module_rename
Task --> "0..1" PlannedModule : module_create
Task --> "0..1" PlannedModule : target

%% File operations
Task --> "0..1" File : file_modify
Task --> "0..1" File : file_delete
Task --> "0..1" File : file_move
Task --> "0..1" File : file_rename
Task --> "0..1" PlannedFile : file_create
Task --> "0..1" PlannedFile : target

%% Struct operations
Task --> "0..1" Struct : struct_modify
Task --> "0..1" Struct : struct_delete
Task --> "0..1" Struct : struct_move
Task --> "0..1" Struct : struct_rename
Task --> "0..1" PlannedStruct : struct_create
Task --> "0..1" PlannedStruct : target

%% Function operations
Task --> "0..1" Function : function_modify
Task --> "0..1" Function : function_delete
Task --> "0..1" Function : function_move
Task --> "0..1" Function : function_rename
Task --> "0..1" PlannedFunction : function_create
Task --> "0..1" PlannedFunction : target

%% Feedback — one review item, attached to exactly one target
Feedback --> "0..*" ReviewedNode : reviews

%% ==================================================
%% NOTES
%% ==================================================

note for Group "A Group contains either subgroups or leaf contents, never both; a leaf Group — a Group with no subgroups — holds Services and Entities and at least one Service."
note for Service "Calls, publishes, and subscribes may cross Groups. Reads and writes are private to Group."
note for Component "A Component claims many code nodes; each code node is claimed by exactly one Component, never shared, and the merge gate requires every Component to claim at least one code node."
note for ImplementationConstraint "An implementation constraint binds all of tier 4 unless it carries one applies-to edge per Language it binds; every applies-to target is a Language node."
note for Agent "One per definition file under `.opencode/agents/`, its FQN `agent.<file-stem>` — the extension-stripped file name, e.g. `agent.go-frontend-implementer` — located at that file's path and line span."
note for PlanPhase "Carries `number`, `title`, `deliverable`, a recorded `status`, and a stored `completion` latch — `Some(true)` once the phase's completion verdict has held, absent until latched. Completion is derived: a phase owning at least one task, every task `done` or `cancelled`, a valid `review:implementation-phase-<n>` stamp present (the implementation-phase review stamp's content sha over the phase definition), and zero open Feedback reviewing the phase or its tasks. A plan-write save latches it one-way — never clearing it — so a completed phase stays terminal after the evidence that completed it has gone; the scan projects the same cell from the same evidence. There are no recorded-review columns and no plan-level review verb: the reviewer issues the phase verdict with `apg plan stamp <project> review:implementation-phase-<n>`, which prints the content sha it recorded. `apg plan verify` runs the stamp gate: it refuses on each missing and each stale required name — the three spine tiers' `lint:`/`review:` names (`requirements`, `domain`, `solution`), `review:global` when the change-set touches the global layer, and, while a phase lacks the stored `completion` latch, `review:plan-skeleton`, `review:plan-holistic` and one `review:plan-phase-<n>` per unlatched phase — beside the unresolved-Feedback arm; the phase's own derived `completion` verdict is reported in that green summary, not enforced by it."
note for Task "A task's own properties are title and status; its assigned Agent, the Component it implements, and the code it touches are edges. The status is one of planned, started, done or cancelled, with exactly four legal moves — planned to started, planned to cancelled, started to done, started to cancelled — and done and cancelled terminal; an unset status reads planned. Every task assigns exactly one Agent and names exactly one Component it implements. Move/rename: operation edge to existing source plus target edge to matching planned destination. Create: operation edge to planned destination only. Target-less tasks are allowed for no-change activities."
note for Feedback "A review item attached to exactly one target; reviews targets any Module, Function, Struct, File, Requirement, PlanPhase, Task, Stakeholder, Entity, System, Container, Component, User, DomainGroup, Value, Service, Person, Constraint or Note. A new Feedback is open with an empty disposition; the coordinator's action sets actioned with disposition fixed or wont-fix; the reviewer's resolve sets resolved (terminal), while reject returns it to open with disposition rejected. An artifact is done only when every Feedback on it is resolved, and a phase's completion is derived and latched from a non-empty task set, every task terminal, a valid `review:implementation-phase-<n>` stamp and zero open Feedback — reported by the plan readers and by the verify gate's green summary; there is no milestone verb."
```