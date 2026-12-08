"""
Load the extension and hold the helpers that the generated modules share.
"""

from __future__ import annotations

import collections.abc
import datetime
import functools
import importlib
import sys
import typing

import pydantic

# Without this, a checkout that lacks the extension reports a circular
# import, because Python then looks for `native` in the package itself.
try:
    from . import native
    from .native import Dumped, PanicException, Revalidate
except ImportError as error:
    raise ImportError(
        f"the native extension {__package__}.native is missing or was built for another platform; "
        "run `bimetal build` to build it"
    ) from error

# `bimetal build` assigns these from the contract: the hash of the contract,
# which the extension must match, the schema of each model by its key, and the
# module and name of each error's class by the error's key, which the extension
# raises a typed error as, and the packages of the applications that this one
# imports from, whose classes the extension makes too.
CONTRACT: str
NATIVE_SCHEMAS: list[typing.Any]
NATIVE_ERRORS: dict[str, tuple[str, str]]
NATIVE_DEPENDENCIES: tuple[str, ...]

# The classes that each models module registers by key, whose instances the
# extension makes as Pydantic would validate them.
NATIVE_CLASSES: dict[str, typing.Any] = {}


class Crossing:
    """
    The context of a dump that crosses into Rust, which `JsonValue` reads.

    Notes:
        Every package has its own runtime, and a dump crosses with the context of the package whose function it calls,
        while the models of a package that it imports from read their own runtime's. So `JsonValue` checks for the
        marker attribute, which each runtime's class has, rather than for this runtime's instance.
    """

    __bimetal_crossing__: typing.ClassVar[bool] = True


CROSSING = Crossing()

# What the extension reads as it is, inside a JSON value.
PLAIN = frozenset({str, int, float, bool, type(None)})

NANOSECONDS = 1_000_000_000

Function = typing.TypeVar("Function", bound=collections.abc.Callable[..., typing.Any])

__all__ = [
    "Adapter",
    "ArrowArrayExportable",
    "ArrowSchemaExportable",
    "ArrowStreamExportable",
    "Dumped",
    "Duration",
    "ExternalVariant",
    "JsonValue",
    "PanicException",
    "Revalidate",
    "bound",
    "external_name",
    "host_callback",
    "native",
    "native_resource",
    "register_classes",
    "restore_host",
    "type_adapter",
]


# ---------------------------------------------------------------------------
# Contract
# ---------------------------------------------------------------------------


def register_classes(classes: dict[str, typing.Any]) -> None:
    """
    Record the classes of one models module by their keys.
    """
    NATIVE_CLASSES.update(classes)


def require_contract() -> None:
    """
    Refuse an extension built from other Rust sources than this package.

    Notes:
        Such an extension, such as one built before a `git pull`, would fail at the first call that it lacks.

    Raises:
        ImportError: If the extension's contract hash is not `CONTRACT`.
    """
    if getattr(native, "__bimetal_contract__", None) != CONTRACT:
        raise ImportError(
            f"the native extension {__package__}.native was built from other Rust sources than this package; "
            "run `bimetal build` to rebuild it"
        )


require_contract()


# ---------------------------------------------------------------------------
# JSON values
# ---------------------------------------------------------------------------


def json_into_rust(value: typing.Any) -> typing.Any:
    """
    Return what crosses for a Python value inside a `serde_json::Value`.

    Notes:
        A date is ISO 8601 text, and a naive `datetime` fails here, because Rust could not tell which instant it
        means. Bytes are a list of integers, and a NumPy array is a list.

    Raises:
        ValueError: If a `datetime` has no UTC offset.
    """
    if type(value) in PLAIN:
        return value
    # `isinstance` leaves the element types of a narrowed container unknown,
    # which strict pyright reports even through a typed local; mypy reads them
    # as `Any`.
    if isinstance(value, dict):
        mapping: dict[typing.Any, typing.Any] = value  # pyright: ignore[reportUnknownVariableType]
        return {key: item if type(item) in PLAIN else json_into_rust(item) for key, item in mapping.items()}
    if isinstance(value, (list, tuple)):
        sequence: list[typing.Any] | tuple[typing.Any, ...] = value  # pyright: ignore[reportUnknownVariableType]
        return [item if type(item) in PLAIN else json_into_rust(item) for item in sequence]
    if isinstance(value, pydantic.BaseModel):
        return json_into_rust(value.model_dump(mode="python", by_alias=True))
    if isinstance(value, datetime.datetime):
        if value.utcoffset() is None:
            raise ValueError(
                f"datetime {value.isoformat()} has no UTC offset; pass an aware datetime, "
                "such as datetime.now(timezone.utc)"
            )
        return value.isoformat()
    if isinstance(value, datetime.date):
        return value.isoformat()
    if isinstance(value, bytes):
        return list(value)
    # No value is an array before NumPy is imported.
    numpy = sys.modules.get("numpy")
    if numpy is not None and isinstance(value, numpy.ndarray):
        return value.tolist()
    return value


def write_json_value(value: typing.Any, info: pydantic.SerializationInfo) -> typing.Any:
    """
    Write a JSON value by the rules of `json_into_rust` in a dump that crosses into Rust, and as it is otherwise.
    """
    return json_into_rust(value) if getattr(info.context, "__bimetal_crossing__", False) else value


# A `serde_json::Value`, which is any JSON, so Python takes any value for it.
# Only a dump that crosses into Rust writes it by the rules above. Every other
# dump writes it as Pydantic does, from the value that the function returns.
JsonValue: typing.TypeAlias = typing.Annotated[
    typing.Any,
    pydantic.PlainSerializer(write_json_value, when_used="json"),
]


# ---------------------------------------------------------------------------
# Results
# ---------------------------------------------------------------------------


@functools.cache
def numpy_frombuffer() -> typing.Any:
    """
    Return `numpy.frombuffer`, imported once on first use.
    """
    return importlib.import_module("numpy").frombuffer


def restore_host(value: typing.Any, spec: typing.Any) -> typing.Any:
    """
    Return a native result with its bytes and buffers in their Python types.

    Args:
        value: The value that the extension returned.
        spec: Where the value holds bytes or buffers, as the contract describes its type.

    Returns:
        The value, with `bytes` for each byte list and a NumPy array for each buffer.
    """
    if value is None or spec is None:
        return value
    kind = spec[0]
    if kind == "bytes":
        return bytes(value)
    if kind == "buffer":
        return numpy_frombuffer()(value, dtype=spec[1])
    if kind == "list":
        return [restore_host(item, spec[1]) for item in value]
    if kind == "map":
        return {key: restore_host(item, spec[1]) for key, item in value.items()}
    if kind == "tuple":
        return tuple(restore_host(item, item_spec) for item, item_spec in zip(value, spec[1]))
    if kind == "named":
        return restore_host(value, NATIVE_SCHEMAS[spec[1]])
    if kind == "struct":
        fields = spec[1] if len(spec) > 1 else None
        return value if fields is None else {key: restore_host(item, fields.get(key)) for key, item in value.items()}
    if kind == "tagged":
        variants = spec[2] if len(spec) > 2 else None
        fields = variants.get(value.get(spec[1])) if variants is not None else None
        return value if fields is None else {key: restore_host(item, fields.get(key)) for key, item in value.items()}
    # A variant without data is its name, which crosses as it is.
    if kind == "external" and isinstance(value, dict):
        entries: dict[str, typing.Any] = value  # pyright: ignore[reportUnknownVariableType]
        variants = spec[1] if len(spec) > 1 else None
        if variants is None:
            return entries
        return {name: restore_host(item, variants.get(name)) for name, item in entries.items()}
    # Pydantic validates the other kinds, such as `json`, as they arrive.
    return value


# ---------------------------------------------------------------------------
# Externally tagged enums
# ---------------------------------------------------------------------------


class ExternalVariant(pydantic.BaseModel):
    """
    A variant of an externally tagged enum, which crosses as Serde writes it.

    Notes:
        A variant without data is its name, and a variant with data is an object whose only key is its name. Each
        variant's model declares which variant it is and what it carries, reads that form, and writes it back.
    """

    __bimetal_variant__: typing.ClassVar[str]
    __bimetal_form__: typing.ClassVar[typing.Literal["unit", "value", "fields"]]

    @pydantic.model_validator(mode="before")
    @classmethod
    def __bimetal_read__(cls, value: typing.Any) -> typing.Any:
        """
        Read the variant's wire form as the fields of its model.
        """
        variant = cls.__bimetal_variant__
        # Serde also reads a variant without data from its name with null.
        if cls.__bimetal_form__ == "unit":
            return {} if value in (variant, {variant: None}) else value
        if not isinstance(value, dict):
            return value
        entries: dict[str, typing.Any] = value  # pyright: ignore[reportUnknownVariableType]
        if len(entries) != 1 or variant not in entries:
            return entries
        payload = entries[variant]
        return {"value": payload} if cls.__bimetal_form__ == "value" else payload

    @pydantic.model_serializer(mode="wrap")
    def __bimetal_write__(self, handler: pydantic.SerializerFunctionWrapHandler) -> typing.Any:
        """
        Write the variant's fields in its wire form.
        """
        variant = self.__bimetal_variant__
        if self.__bimetal_form__ == "unit":
            return variant
        fields: typing.Any = handler(self)
        # Inside a recursive model, Pydantic runs this again on what it wrote.
        if written(fields, variant):
            return fields
        if self.__bimetal_form__ == "value":
            # `exclude_none` leaves out a `None` value, which Serde writes as
            # null under the variant's name.
            return {variant: fields.get("value")}
        return {variant: fields}


def written(value: typing.Any, variant: str) -> bool:
    """
    Return whether `value` is already the wire form of the variant `variant` with data.
    """
    return isinstance(value, dict) and len(value) == 1 and variant in value  # pyright: ignore[reportUnknownArgumentType]


def external_name(value: typing.Any) -> str | None:
    """
    Return the wire name of a value of an externally tagged enum, which picks the model that reads it.

    Returns:
        The variant's wire name, or `None` for a value of no variant's form.
    """
    if isinstance(value, ExternalVariant):
        return value.__bimetal_variant__
    if isinstance(value, str):
        return value
    if isinstance(value, dict) and len(value) == 1:  # pyright: ignore[reportUnknownArgumentType]
        entries: dict[str, typing.Any] = value  # pyright: ignore[reportUnknownVariableType]
        return next(iter(entries))
    return None


# ---------------------------------------------------------------------------
# Durations
# ---------------------------------------------------------------------------


def duration_from_wire(value: typing.Any) -> typing.Any:
    """
    Read Serde's `{"secs": ..., "nanos": ...}` of a `std::time::Duration` as its nanoseconds.

    Raises:
        ValueError: If `value` is a dictionary of another form.
    """
    if not isinstance(value, dict):
        return value
    parts: dict[str, typing.Any] = value  # pyright: ignore[reportUnknownVariableType]
    secs, nanos = parts.get("secs"), parts.get("nanos")
    if (
        parts.keys() != {"secs", "nanos"}
        or type(secs) is not int
        or type(nanos) is not int
        or secs < 0
        or not 0 <= nanos < NANOSECONDS
    ):
        raise ValueError(
            "a duration is its nanoseconds, or Serde's {secs, nanos} of whole seconds and the nanoseconds below one"
        )
    return secs * NANOSECONDS + nanos


def duration_to_wire(nanoseconds: int) -> dict[str, int]:
    """
    Write a duration's nanoseconds as Serde's `{"secs": ..., "nanos": ...}`.
    """
    secs, nanos = divmod(nanoseconds, NANOSECONDS)
    return {"secs": secs, "nanos": nanos}


# A `std::time::Duration` is its nanoseconds here, a non-negative `int`. Serde
# writes it as `{"secs": ..., "nanos": ...}`, which this reads and writes; a
# model dumps it in that form too, since its dump is what crosses.
Duration: typing.TypeAlias = typing.Annotated[
    int,
    pydantic.BeforeValidator(duration_from_wire),
    pydantic.Strict(),
    pydantic.Field(ge=0),
    pydantic.PlainSerializer(duration_to_wire, return_type=dict[str, int]),
]


# ---------------------------------------------------------------------------
# Calls
# ---------------------------------------------------------------------------


def native_resource(value: typing.Any, resource_type: typing.Any, parameter: str) -> typing.Any:
    """
    Return the native object of a generated resource that an argument passes.

    Raises:
        TypeError: If `value` is not an instance of `resource_type`.
    """
    if not isinstance(value, resource_type):
        raise TypeError(f"argument '{parameter}' must be a {resource_type.__name__}, not {type(value).__name__}")
    return value.native_resource


def bound(function: typing.Any) -> collections.abc.Callable[[Function], Function]:
    """
    Return a decorator that puts the native function `function` in place of a brief one that only passes its
    arguments on.

    Notes:
        The native function takes the module of the function it replaces, so a call runs no Python frame.
    """

    def bind(wrapper: Function) -> Function:
        function.__module__ = wrapper.__module__
        return typing.cast(Function, function)

    return bind


def host_callback(function: typing.Any, parameters: list[Adapter]) -> typing.Any:
    """
    Return what Rust calls in place of a callback whose arguments reach a numeric buffer.

    Notes:
        Pydantic validates each argument as the function's types say.

    Raises:
        TypeError: If `function` is not callable.
    """
    if not callable(function):
        raise TypeError(f"expected a callable, not {type(function).__name__}")

    def call(*arguments: typing.Any) -> typing.Any:
        return function(*[adapter.validate(argument) for adapter, argument in zip(parameters, arguments)])

    return call


# ---------------------------------------------------------------------------
# Adapters
# ---------------------------------------------------------------------------


@functools.cache
def type_adapter(annotation: typing.Any, arbitrary_types: bool = False) -> pydantic.TypeAdapter[typing.Any]:
    """
    Return Pydantic's adapter of `annotation`.

    Notes:
        Adapters are cached because constructing one costs far more than a typical native call.
    """
    config = pydantic.ConfigDict(arbitrary_types_allowed=True) if arbitrary_types else None
    return pydantic.TypeAdapter(annotation, config=config)


def dump_json_mode(
    validate: collections.abc.Callable[[typing.Any], typing.Any],
    dump: collections.abc.Callable[..., typing.Any],
    value: typing.Any,
) -> typing.Any:
    """
    Validate `value`, and dump it in JSON mode for a crossing into Rust.
    """
    return dump(validate(value), by_alias=True, mode="json", context=CROSSING)


class Adapter:
    """
    The validator and writer of one type, which builds Pydantic's adapter at its first call.

    Notes:
        `dump` validates a value that the extension cannot read, and writes it in JSON mode.
    """

    __slots__ = ("annotation", "arbitrary_types", "dump", "validate")

    validate: collections.abc.Callable[[typing.Any], typing.Any]
    dump: collections.abc.Callable[[typing.Any], typing.Any]

    def __init__(self, annotation: collections.abc.Callable[[], typing.Any], arbitrary_types: bool = False) -> None:
        self.annotation = annotation
        self.arbitrary_types = arbitrary_types
        self.validate = self.validate_first
        self.dump = self.dump_first

    def load(self) -> None:
        """
        Build Pydantic's adapter, and call it from now on.
        """
        adapter = type_adapter(self.annotation(), self.arbitrary_types)
        self.validate = functools.partial(adapter.validate_python, strict=False)
        self.dump = functools.partial(dump_json_mode, adapter.validate_python, adapter.dump_python)

    def validate_first(self, value: typing.Any) -> typing.Any:
        """
        Build the adapter, then validate `value`.
        """
        self.load()
        return self.validate(value)

    def dump_first(self, value: typing.Any) -> typing.Any:
        """
        Build the adapter, then dump `value`.
        """
        self.load()
        return self.dump(value)


# ---------------------------------------------------------------------------
# Arrow
# ---------------------------------------------------------------------------


class ArrowArrayExportable(typing.Protocol):
    """
    A producer of an Arrow array through the Arrow PyCapsule interface, such as pyarrow, polars or DuckDB.
    """

    def __arrow_c_array__(self, requested_schema: object | None = None) -> tuple[object, object]: ...


class ArrowStreamExportable(typing.Protocol):
    """
    A producer of an Arrow stream through the Arrow PyCapsule interface.
    """

    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...


class ArrowSchemaExportable(typing.Protocol):
    """
    A producer of an Arrow schema through the Arrow PyCapsule interface.
    """

    def __arrow_c_schema__(self) -> object: ...
