import pytest

from ish import ContextStore, DocumentIndex, ProgressiveContext
from ish._kernel import IshError


def test_document_index_projects_rust_retrieval_and_handle_lifetime():
    source = "service:\n  name: ledger\n  retries: 4\n"
    with DocumentIndex(source) as index:
        assert "format=yaml" in index.inspect()
        assert "ledger" in index.search("ledger")
        assert "name:" in index.compare([{"label": "name", "query": "ledger"}])
        assert index.read(path="service.name") == 'path=service.name\n"ledger"'
        assert index.read(full=True) == source
        with pytest.raises(IshError, match="limit must be a non-negative integer"):
            index.search("ledger", limit=-1)
        assert index.stats()["search_calls"] == 2
        assert index.stats()["full_read_calls"] == 1
    with pytest.raises(IshError, match="Invalid document index handle"):
        index.stats()


@pytest.mark.asyncio
async def test_progressive_context_binds_a_default_document_key():
    context = ContextStore()
    context.set("manual", "ledger")
    tools = ProgressiveContext(context).agent_tools(default_key="manual")
    assert [tool.name for tool in tools] == ["blackboard"]
    assert "ledger" in await tools[0](action="read")
