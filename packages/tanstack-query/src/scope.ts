// A structured segment cannot alias a string procedure path.
export function scopedKey(
	base: readonly unknown[] = ["rspc"],
	scope?: string | null,
) {
	return scope === undefined ? base : [...base, { scope }];
}
