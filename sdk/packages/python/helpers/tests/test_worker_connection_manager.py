from iii_helpers.worker_connection_manager import AuthResult


def test_auth_result_omits_unrestricted_worker_names():
    expected = (
        '{"namespaces":{},"allowed_functions":[],"forbidden_functions":[],'
        '"allow_function_registration":true,"function_registration_prefix":null,"context":{}}'
    )
    assert AuthResult().model_dump_json() == expected
    assert AuthResult(worker_names=None).model_dump_json() == expected
    assert "worker_names" not in AuthResult().model_dump()


def test_auth_result_preserves_worker_name_lists():
    for names in ([], ["billing"]):
        result = AuthResult(worker_names=names)
        assert result.model_dump()["worker_names"] == names
        assert AuthResult.model_validate_json(result.model_dump_json()).worker_names == names
