"""A function id carried as data, not a registration or a routing credential."""

from __future__ import annotations

from typing import TYPE_CHECKING, Any, Generic, TypeVar, cast

from pydantic import GetCoreSchemaHandler, GetJsonSchemaHandler
from pydantic.json_schema import JsonSchemaValue
from pydantic_core import CoreSchema, core_schema

from .invocation_context import current_client

if TYPE_CHECKING:
    from .iii import III

InputT = TypeVar("InputT")
OutputT = TypeVar("OutputT")

FUNCTION_REF_MARKER = "x-iii-function-ref"


class PayloadFunctionRef(str, Generic[InputT, OutputT]):
    """A typed function id that serializes as a JSON string.

    The type arguments describe the call, not the wire data. Use a Pydantic
    field with this type to declare the reference to the engine. Calls use the
    active SDK client by default and always route through the engine.
    """

    __slots__ = ()

    def __new__(cls, function_id: str) -> PayloadFunctionRef[InputT, OutputT]:
        if not isinstance(function_id, str) or not function_id.strip():
            raise ValueError("PayloadFunctionRef requires a nonblank function id string")
        return super().__new__(cls, function_id)

    @property
    def id(self) -> str:
        return str(self)

    @classmethod
    def __get_pydantic_core_schema__(cls, source: Any, handler: GetCoreSchemaHandler) -> CoreSchema:
        return core_schema.no_info_after_validator_function(
            cls,
            core_schema.str_schema(strict=True),
            serialization=core_schema.plain_serializer_function_ser_schema(str, return_schema=core_schema.str_schema()),
        )

    @classmethod
    def __get_pydantic_json_schema__(cls, schema: CoreSchema, handler: GetJsonSchemaHandler) -> JsonSchemaValue:
        return {**handler(schema), FUNCTION_REF_MARKER: True}

    def _request(self, sdk: III, payload: InputT, timeout_ms: int | None, metadata: Any) -> dict[str, Any]:
        return {
            "function_id": self.id,
            "payload": payload,
            "timeout_ms": timeout_ms,
            "metadata": metadata,
            "dispatch": "remote",
            "namespace": sdk._destination_worker_namespace(),
        }

    def call(
        self, payload: InputT, *, client: III | None = None, timeout_ms: int | None = None, metadata: Any = None
    ) -> OutputT:
        """Make a routed request/response call using the current or explicit client."""
        sdk = current_client() if client is None else client
        return cast(OutputT, sdk.call(self._request(sdk, payload, timeout_ms, metadata)))

    async def call_async(
        self, payload: InputT, *, client: III | None = None, timeout_ms: int | None = None, metadata: Any = None
    ) -> OutputT:
        """Make the same routed call without blocking the calling event loop."""
        sdk = current_client() if client is None else client
        return cast(OutputT, await sdk.call_async(self._request(sdk, payload, timeout_ms, metadata)))


def has_function_ref(schema: Any) -> bool:
    """Detect explicit markers only at schema positions, not in examples or defaults.

    Shape validation and reference resolution belong to the engine. In
    particular markers under unsupported applicators still need negotiation.
    """
    pending = [schema]
    seen: set[int] = set()
    while pending:
        node = pending.pop()
        if not isinstance(node, dict) or id(node) in seen:
            continue
        seen.add(id(node))
        if FUNCTION_REF_MARKER in node:
            return True
        for key in ("properties", "patternProperties", "$defs", "definitions", "dependentSchemas", "dependencies"):
            children = node.get(key)
            if isinstance(children, dict):
                pending.extend(children.values())
        for key in ("allOf", "anyOf", "oneOf", "prefixItems", "items"):
            children = node.get(key)
            if isinstance(children, list):
                pending.extend(children)
        for key in (
            "not", "if", "then", "else", "items", "additionalItems", "contains",
            "additionalProperties", "unevaluatedItems", "unevaluatedProperties", "propertyNames", "contentSchema",
        ):
            pending.append(node.get(key))
    return False
