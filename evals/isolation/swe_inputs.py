"""Verified Linux x86_64 inputs for the Django subset of SWE-bench Verified."""

BASE = "python@sha256:5be5aaecb962a41567bc8041f1e9e3432cb085b037fe057f9a562630b2e4b370"
RUNTIME = "agistack-swe-django:3.10-v1"
GIT = (
    "https://deb.debian.org/debian/pool/main/g/git/git_2.39.5-0+deb12u3_amd64.deb",
    "637a85ddd6247fab13bdd0592f2f39aff04ce4dbf0655d3ab553ac359a38ce6f",
)
HARNESS = (
    "https://files.pythonhosted.org/packages/07/1e/4dc8776598c875f03329df3f2d80ef1839811b8937baded434d55d5fd5e5/swebench-4.0.3-py3-none-any.whl",
    "30b20a1cca4a287b7b120e5c9d19b1642d8f2118e04ff0d680e9113f666f3cb5",
)

WHEELS = {
    "MarkupSafe-3.0.2-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64.whl": "bbcb445fa71794da8f178f0f6d66789a28d7319071af7a496d4d507ed566270d",
    "asgiref-3.8.1-py3-none-any.whl": "3e1e3ecc849832fe52ccf2cb6686b7a55f82bb1d6aee72a58826471390335e47",
    "jinja2-3.1.6-py3-none-any.whl": "85ece4451f492d0c13c5dd7c13a64681a86afae63a5f347908daf103ce6d2f67",
    "pillow-10.4.0-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64.whl": "e4d49b85c4348ea0b31ea63bc75a9f3857869174e2bf17e7aba02945cd218e6f",
    "psycopg2_binary-2.9.10-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64.whl": "7f4152f8f76d2023aac16285576a9ecd2b11a9895373a1f10fd9db54b3ff06b4",
    "pytz-2024.1-py2.py3-none-any.whl": "328171f4e3623139da4983451950b28e95ac706e13f3f2630a879749e7a8b319",
    "sqlparse-0.5.3-py3-none-any.whl": "cf2196ed3418f3ba5de6af7e82c694a9fbdbfecccdfc72e281548517081f16ca",
    "typing_extensions-4.12.2-py3-none-any.whl": "04e5ca0351e0f3f85c6853954072df659d0d13fac324d0072316b67d7794700d",
    "tzdata-2024.1-py2.py3-none-any.whl": "9068bc196136463f5245e51efda838afa15aaeca9903f49050dfa2679db4d252",
}

# Keyed by immutable upstream Django commit.
SOURCE = {
    "0c42cdf0d2422f4c080e93594d5d15381d6e955e": "f3d7a03efaa358db602d3ff78fe55649354d90bbc9815e4aad0a6c4253ff13df",
    "2c7846d992ca512d36a73f518205015c88ed088c": "ee2e6694f635e2d358dddcfab980a5c7697f620566757e87bb68c920b58ef8d3",
    "3fb7c12158a2402f0f80824f6778112071235803": "d12f075f23f4500caba0f6bd155174ed07ce8c1966b96365fc2da0d07c0acda8",
    "647480166bfe7532e8c471fef0146e3a17e6c0c9": "e7a50c11ffb6749669bdd2ef9029f65c0086cb353a4e98c33559c03a6fd9fce7",
    "6599608c4d0befdcb820ddccce55f183f247ae4f": "ba186b1aca493757aa889f96b1b1c6a4e3d46ada181d4936c07bf962f0f7ad88",
    "8180ffba21bf10f4be905cb0d4890dc2bcff2788": "f790fb16e5166a3f9e9b3a7058989aabd819bc86224edf68e8c61ea0889ba210",
    "8954f255bbf5f4ee997fd6de62cb50fc9b5dd697": "0c6c063d2ec419f46ca5f678dceca00eb81fae3938c5fdaf43616b025c356199",
    "d746f28949c009251a8741ba03d156964050717f": "34cba52c8ded5cfe43897e1b576467cd4d4fa002df7673544e81c76039c9d0b1",
    "e64c1d8055a3e476122633da141f16b50f0c4a2d": "180738a2ba924a98fadac2d1fcc48fb3daf0e24a838829e3c66c397c0a3031b5",
    "f8c43aca467b7b0c4bb0a7fa41362f90b610b8df": "d86f7ad4eeff377733cd5bb9e8ac37496be948ba45aac92ea64796f649b002b5",
}
