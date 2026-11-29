import { useRef, useState } from 'react';
import { LogsGrid } from '@/components/logs/LogsGrid';
import {
	ACTIVITIES_PAGE_SIZE,
	useActivities,
} from '@/hooks/logs/useActivities';
import { useDebounce } from '@/hooks/useDebounce';
import type {
	ActivityListFilter,
	SortColumn,
	SortDir,
} from '@/lib/api/activity';

export default function LogsPage() {
	const [page, setPage] = useState(0);
	const [presetFilter, setPresetFilter] = useState<ActivityListFilter>({});
	const [sort, setSort] = useState<SortColumn>('timestamp');
	const [dir, setDir] = useState<SortDir>('desc');
	const [searchValue, setSearchValue] = useState('');
	const cachedTotal = useRef<number | null>(null);

	const debouncedSearch = useDebounce(searchValue, 300);

	const filter: ActivityListFilter = {
		...presetFilter,
		...(debouncedSearch !== '' ? { search: debouncedSearch } : {}),
	};

	const isSearching = debouncedSearch !== '';
	// disable the count when searching
	const needsCount = page === 0 && !isSearching;

	const { data, isFetching: isLoading } = useActivities({
		top: ACTIVITIES_PAGE_SIZE,
		skip: page * ACTIVITIES_PAGE_SIZE,
		filter,
		sort,
		dir,
		count: needsCount,
	});

	if (data?.total != null) {
		cachedTotal.current = data.total;
	}

	const total = isSearching ? null : (data?.total ?? cachedTotal.current);
	const totalPages =
		total != null ? Math.max(1, Math.ceil(total / ACTIVITIES_PAGE_SIZE)) : null;

	function handlePresetChange(next: ActivityListFilter) {
		setPresetFilter(next);
		setPage(0);
	}

	function handleSortChange(col: SortColumn, nextDir: SortDir) {
		setSort(col);
		setDir(nextDir);
		setPage(0);
	}

	function handleSearchChange(value: string) {
		setSearchValue(value);
		setPage(0);
	}

	return (
		<LogsGrid
			isLoading={isLoading}
			activities={data?.items ?? []}
			page={page}
			totalPages={totalPages}
			total={total}
			hasMore={data?.has_more ?? false}
			onPageChange={setPage}
			presetFilter={presetFilter}
			onPresetChange={handlePresetChange}
			sort={sort}
			dir={dir}
			onSortChange={handleSortChange}
			searchValue={searchValue}
			onSearchChange={handleSearchChange}
		/>
	);
}
