// pocket-wasi refuses modules that don't export this, the sign that they linked
// libpocket. libpocket's imports can't serve: the linker drops the ones nothing
// calls (jq has no chdir), so a correctly built module may import none of
// them. Rename it to __pocket_v2 if the contract between libpocket and
// pocket-wasi ever changes incompatibly.
__attribute__((export_name("__pocket_v1"))) void __pocket_v1(void) {}
