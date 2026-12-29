import json
from pathlib import Path

import pytest

from iii_helpers.worker_connection_manager import AuthResult

VECTORS = Path(__file__).parents[4] / "fixtures/protocol/worker-names/vectors.json"


@pytest.mark.parametrize("case", json.loads(VECTORS.read_text())["cases"], ids=lambda case: case["name"])
def test_worker_names_vectors(case):
    result = AuthResult.model_validate(case["auth_result"])
    sent = json.loads(result.model_dump_json())
    fields = ("worker_names", "worker_name_prefixes")
    assert {key: value for key, value in sent.items() if key in fields} == case["sent"]


def test_auth_result_omits_unset_name_grants():
    expected = (
        '{"namespaces":{},"allowed_functions":[],"forbidden_functions":[],'
        '"allow_function_registration":true,"function_registration_prefix":null,"context":{}}'
    )
    assert AuthResult().model_dump_json() == expected
    assert AuthResult(worker_names=None, worker_name_prefixes=None).model_dump_json() == expected
    assert "worker_names" not in AuthResult().model_dump()
    assert "worker_name_prefixes" not in AuthResult().model_dump()


def test_auth_result_preserves_worker_name_lists():
    for names in ([], ["billing"]):
        result = AuthResult(worker_names=names)
        assert result.model_dump()["worker_names"] == names
        assert AuthResult.model_validate_json(result.model_dump_json()).worker_names == names
