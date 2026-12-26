import ish


def test_storage_creator_ignores_file_path():
    store = ish.Persistence(path="missing-directory/ignored.db", capacity=8, storage=lambda request: None)
    store.close()
